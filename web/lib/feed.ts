// Market-data client: subscribes to the gateway's conflated feed, keeps an L2 book in
// step with the feed sequence, recovers from gaps with a fresh snapshot, reconnects with
// backoff, keeps a trade tape and detects sweeps (one taker eating several levels).

import { OrderBook } from "./book";
import type { ConflatedMsg, DeltaMsg, ServerMsg, Side, SnapshotMsg, TradeMsg } from "./protocol";

export type FeedState = "idle" | "connecting" | "live" | "resyncing" | "offline";

export interface Trade {
  /** Unique for the page's lifetime: snapshot epoch and feed sequence. */
  key: string;
  seq: number;
  engineSeq: number;
  price: number;
  qty: number;
  aggressor: Side;
  /** Wall time the trade reached this client (ms). */
  at: number;
  /** Id of the sweep this trade belongs to, if any. */
  sweepId: number | null;
}

export interface SweepFill {
  price: number;
  qty: number;
  /** Resting size at the level before the sweep reached it. */
  q0: number;
}

export interface Sweep {
  id: number;
  side: Side;
  engineSeq: number;
  qty: number;
  levels: number;
  avg: number;
  /** Levels eaten, in match order (from the touch outwards). */
  fills: SweepFill[];
  /** Wall time the sweep reached this client (ms). */
  at: number;
}

export interface WebSocketLike {
  readyState: number;
  onopen: ((ev: unknown) => void) | null;
  onclose: ((ev: unknown) => void) | null;
  onerror: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  send(data: string): void;
  close(code?: number, reason?: string): void;
}

export type SocketFactory = (url: string) => WebSocketLike;

export interface FeedOptions {
  /** WebSocket URL, or a function resolving it at connect time. */
  url: string | (() => string);
  conflateMs?: number;
  /** Distinct price levels one taker must cross to count as a sweep. */
  sweepMinLevels?: number;
  /**
   * A sweep must also be this many times the p99 size of recent taker orders, so ordinary
   * takers that happen to cross thin levels do not count. Applies once enough are seen.
   */
  sweepSizeFactor?: number;
  tapeSize?: number;
  socketFactory?: SocketFactory;
  now?: () => number;
  /** Backoff bounds for reconnects (ms). */
  backoffMinMs?: number;
  /**
   * Give up on a socket that has not opened by then. A connection the browser blocks
   * (e.g. by CSP) or a black-holed network never fires close, so without this the feed
   * would sit in "connecting" forever.
   */
  connectTimeoutMs?: number;
  backoffMaxMs?: number;
}

const OPEN = 1;
const GROUP_WINDOW = 512;
const RATE_WINDOW_MS = 1000;
const GROUP_MIN_SAMPLES = 30;

export class MarketFeed {
  readonly book = new OrderBook();
  state: FeedState = "idle";
  /** Newest first. */
  readonly tape: Trade[] = [];
  lastPrice: number | null = null;
  lastAggressor: Side | null = null;
  /** First trade price seen in this session (for the session change). */
  openPrice: number | null = null;
  sweep: Sweep | null = null;
  /** Counters, for the UI footer and tests. */
  gaps = 0;
  snapshots = 0;
  reconnects = 0;
  /**
   * The gateway's error code when it refused the last subscribe or snapshot request (e.g.
   * `subscription_limit` when every market-data slot is taken), until a snapshot arrives.
   * The feed retries with backoff meanwhile.
   */
  rejected: string | null = null;
  /** Increases whenever anything visible changed. */
  version = 0;
  /** Snapshots loaded so far; a new one starts a new sequence space for the tape. */
  private epoch = 0;

  private ws: WebSocketLike | null = null;
  private awaitingSnapshot = false;
  private stopped = true;
  private attempt = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private openTimer: ReturnType<typeof setTimeout> | null = null;
  private sweepSeq = 0;
  private recentTradeTimes: number[] = [];
  /** Sizes of recent taker orders (one per engine command), for the sweep size gate. */
  private readonly groupSizes: number[] = [];
  private readonly listeners = new Set<() => void>();
  private readonly opts: Required<Omit<FeedOptions, "socketFactory">> & { socketFactory: SocketFactory };

  constructor(opts: FeedOptions) {
    this.opts = {
      conflateMs: 50,
      sweepMinLevels: 3,
      sweepSizeFactor: 3,
      tapeSize: 64,
      now: () => Date.now(),
      backoffMinMs: 250,
      backoffMaxMs: 5000,
      connectTimeoutMs: 5000,
      socketFactory: (url) => new WebSocket(url) as unknown as WebSocketLike,
      ...opts,
    };
  }

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    this.clearOpenTimer();
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
      try {
        ws.close(1000, "bye");
      } catch {
        /* already closed */
      }
    }
    this.setState("idle");
  }

  onChange(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** Trades received in the last `windowMs` (at most 1 s; counts trades omitted from batches). */
  tradesInLast(windowMs = 1000): number {
    const cut = this.opts.now() - windowMs;
    const t = this.recentTradeTimes;
    let n = 0;
    for (let i = t.length - 1; i >= 0 && t[i] >= cut; i--) n++;
    return n;
  }

  /** Record trade arrivals and drop those older than the rate window, on every insert. */
  private noteTrades(now: number, count: number): void {
    const t = this.recentTradeTimes;
    for (let i = 0; i < count; i++) t.push(now);
    let drop = 0;
    while (drop < t.length && t[drop] < now - RATE_WINDOW_MS) drop++;
    if (drop) t.splice(0, drop);
  }

  mid(): number | null {
    const b = this.book.bestBid();
    const a = this.book.bestAsk();
    if (b === null || a === null) return null;
    return (a + b) / 2;
  }

  /**
   * Where to centre views: the mid, or with one side empty (a sweep can take a whole thin
   * side) the last trade, else the remaining best price. Null only for an empty book.
   */
  center(): { price: number; kind: "mid" | "last" | "best" } | null {
    const mid = this.mid();
    if (mid !== null) return { price: mid, kind: "mid" };
    if (this.lastPrice !== null && this.book.ready) return { price: this.lastPrice, kind: "last" };
    const best = this.book.bestBid() ?? this.book.bestAsk();
    return best !== null ? { price: best, kind: "best" } : null;
  }

  /** Feed one server message (exposed for tests). */
  handle(msg: ServerMsg): void {
    switch (msg.type) {
      case "snapshot":
        this.onSnapshot(msg);
        break;
      case "conflated":
        this.onConflated(msg);
        break;
      case "delta":
        this.onDelta(msg);
        break;
      case "trade":
        this.onRawTrade(msg);
        break;
      case "error":
        this.onError(msg.code);
        break;
      default:
        break;
    }
  }

  private connect(): void {
    if (this.stopped) return;
    this.setState("connecting");
    let ws: WebSocketLike;
    try {
      ws = this.opts.socketFactory(typeof this.opts.url === "function" ? this.opts.url() : this.opts.url);
    } catch {
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;
    this.clearOpenTimer();
    this.openTimer = setTimeout(() => {
      this.openTimer = null;
      if (this.ws !== ws || ws.readyState === OPEN) return;
      ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
      try {
        ws.close();
      } catch {
        /* never opened */
      }
      this.ws = null;
      this.scheduleReconnect();
    }, this.opts.connectTimeoutMs);
    ws.onopen = () => {
      this.clearOpenTimer();
      this.awaitingSnapshot = true;
      ws.send(JSON.stringify({ type: "subscribe", conflate_ms: this.opts.conflateMs }));
    };
    ws.onmessage = (ev) => {
      if (typeof ev.data !== "string") return;
      let msg: ServerMsg;
      try {
        msg = JSON.parse(ev.data) as ServerMsg;
      } catch {
        return;
      }
      this.handle(msg);
    };
    ws.onerror = () => {
      /* onclose follows */
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.clearOpenTimer();
      this.ws = null;
      this.scheduleReconnect();
    };
  }

  private clearOpenTimer(): void {
    if (this.openTimer) clearTimeout(this.openTimer);
    this.openTimer = null;
  }

  private scheduleReconnect(): void {
    if (this.stopped) return;
    this.setState("offline");
    const { backoffMinMs, backoffMaxMs } = this.opts;
    const base = Math.min(backoffMaxMs, backoffMinMs * Math.pow(2, this.attempt));
    const delay = base * (0.5 + Math.random() * 0.5);
    this.attempt++;
    this.reconnects++;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      this.connect();
    }, delay);
  }

  /**
   * The feed only ever asks for a snapshot (the subscribe, or a fresh one after a gap), so an
   * error while one is awaited means it was refused and none will come on this socket. Drop
   * it and try again with backoff, rather than wait on an open socket forever.
   */
  private onError(code: string): void {
    if (!this.awaitingSnapshot || !this.ws) return;
    this.rejected = code;
    const ws = this.ws;
    this.ws = null;
    ws.onopen = ws.onclose = ws.onerror = ws.onmessage = null;
    try {
      ws.close(1000, "retry");
    } catch {
      /* already closed */
    }
    this.scheduleReconnect();
    this.bump();
  }

  /** Gap: ignore the feed until a fresh snapshot arrives. */
  private resync(): void {
    this.gaps++;
    this.awaitingSnapshot = true;
    this.setState("resyncing");
    if (this.ws && this.ws.readyState === OPEN) this.ws.send(JSON.stringify({ type: "snapshot" }));
  }

  private onSnapshot(msg: SnapshotMsg): void {
    // After a reconnect or a gap the missed trades are gone and the gateway may have
    // restarted its sequence: start a fresh tape rather than splice two histories.
    this.epoch++;
    this.tape.length = 0;
    this.book.applySnapshot(msg);
    this.awaitingSnapshot = false;
    this.snapshots++;
    this.attempt = 0;
    this.rejected = null;
    this.setState("live");
    this.bump();
  }

  private onConflated(msg: ConflatedMsg): void {
    if (this.awaitingSnapshot) return;
    const r = this.book.check(msg.from_seq, msg.seq);
    if (r === "stale") return;
    if (r !== "applied") {
      this.resync();
      return;
    }
    // Sizes before the batch, so a sweep can show what it took.
    const now = this.opts.now();
    this.ingestTrades(msg.trades, now);
    this.noteTrades(now, msg.trades_omitted);
    // Levels a recent sweep took that come back are refills: they start cold.
    const sw = this.sweep;
    const refills: number[] = [];
    if (sw && now - sw.at < 3000) {
      const resting: Side = sw.side === "buy" ? "sell" : "buy";
      for (const l of msg.levels)
        if (l.side === resting && l.qty > 0 && this.book.qtyAt(resting, l.price) === 0 && sw.fills.some((f) => f.price === l.price)) refills.push(l.price);
    }
    this.book.applyConflated(msg, now);
    if (sw) for (const p of refills) this.book.markBorn(sw.side === "buy" ? "sell" : "buy", p, now);
    this.bump();
  }

  private onDelta(msg: DeltaMsg): void {
    if (this.awaitingSnapshot) return;
    const r = this.book.applyDelta(msg, this.opts.now());
    if (r === "gap" || r === "no-snapshot") this.resync();
    else if (r === "applied") this.bump();
  }

  private onRawTrade(msg: TradeMsg): void {
    if (this.awaitingSnapshot) return;
    const r = this.book.check(msg.seq, msg.seq);
    if (r === "stale") return;
    if (r !== "applied") {
      this.resync();
      return;
    }
    this.ingestTrades([msg], this.opts.now());
    this.book.applyTrade(msg);
    this.bump();
  }

  private ingestTrades(trades: readonly TradeMsg[], now: number): void {
    if (!trades.length) return;
    // Group by engine command: one taker order produces trades with one engine_seq.
    let i = 0;
    while (i < trades.length) {
      let j = i;
      while (j < trades.length && trades[j].engine_seq === trades[i].engine_seq) j++;
      this.ingestGroup(trades.slice(i, j), now);
      i = j;
    }
    const last = trades[trades.length - 1];
    this.lastPrice = last.price;
    this.lastAggressor = last.aggressor;
    if (this.openPrice === null) this.openPrice = trades[0].price;
  }

  private ingestGroup(group: TradeMsg[], now: number): void {
    const side = group[0].aggressor;
    const engineSeq = group[0].engine_seq;
    const restingSide: Side = side === "buy" ? "sell" : "buy";
    const continuing = this.sweep && this.sweep.engineSeq === engineSeq ? this.sweep : null;

    const byPrice = new Map<number, number>();
    for (const t of group) byPrice.set(t.price, (byPrice.get(t.price) ?? 0) + t.qty);
    const levels = (continuing ? continuing.fills.length : 0) + byPrice.size;
    const groupQty = group.reduce((a, t) => a + t.qty, 0);

    let sweepId: number | null = null;
    if (continuing || (levels >= this.opts.sweepMinLevels && groupQty >= this.sweepSizeGate())) {
      const fills: SweepFill[] = continuing ? continuing.fills : [];
      for (const [price, qty] of byPrice) {
        const prev = fills.find((f) => f.price === price);
        if (prev) prev.qty += qty;
        else fills.push({ price, qty, q0: Math.max(qty, this.book.qtyAt(restingSide, price)) });
      }
      const qty = fills.reduce((s, f) => s + f.qty, 0);
      const notional = fills.reduce((s, f) => s + f.qty * f.price, 0);
      if (continuing) {
        continuing.qty = qty;
        continuing.levels = fills.length;
        continuing.avg = notional / qty;
        sweepId = continuing.id;
      } else {
        sweepId = ++this.sweepSeq;
        this.sweep = { id: sweepId, side, engineSeq, qty, levels: fills.length, avg: notional / qty, fills, at: now };
      }
    }

    if (!continuing) {
      this.groupSizes.push(groupQty);
      if (this.groupSizes.length > GROUP_WINDOW) this.groupSizes.shift();
    }

    for (const t of group) {
      this.tape.unshift({
        key: `${this.epoch}:${t.seq}`,
        seq: t.seq,
        engineSeq: t.engine_seq,
        price: t.price,
        qty: t.qty,
        aggressor: t.aggressor,
        at: now,
        sweepId,
      });
    }
    this.noteTrades(now, group.length);
    if (this.tape.length > this.opts.tapeSize) this.tape.length = this.opts.tapeSize;
  }

  /** Smallest taker order that can count as a sweep, given recent order sizes. */
  private sweepSizeGate(): number {
    const n = this.groupSizes.length;
    if (n < GROUP_MIN_SAMPLES) return 0;
    const sorted = [...this.groupSizes].sort((a, b) => a - b);
    return this.opts.sweepSizeFactor * sorted[Math.min(n - 1, Math.floor(0.99 * n))];
  }

  private setState(s: FeedState): void {
    if (this.state === s) return;
    this.state = s;
    this.bump();
  }

  private bump(): void {
    this.version++;
    for (const fn of this.listeners) fn();
  }
}
