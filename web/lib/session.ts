// Order session over its own WebSocket: places, amends and cancels orders and keeps the
// owner's open orders and executions from execution reports. The gateway cancels every
// live order of a socket when it closes, so a reconnect starts with no open orders.

import type { ExecReport, ServerMsg, Side } from "./protocol";
import type { SocketFactory, WebSocketLike } from "./feed";

export type SessionState = "idle" | "connecting" | "live" | "offline";
export type OrderType = "limit" | "market";

export interface OwnOrder {
  orderId: number;
  clientOrderId: number;
  side: Side;
  price: number;
  /** Quantity at entry (or after the last amend, plus what was filled). */
  qty: number;
  filled: number;
  leaves: number;
  /** Wall time of the ack (ms). */
  bornAt: number;
}

export type ExecKind = ExecReport["kind"] | "note";

export interface Execution {
  id: number;
  kind: ExecKind;
  side: Side | null;
  orderId: number | null;
  engineSeq: number;
  qty: number;
  /** Average price for fills merged from one command, else the report price. */
  price: number | null;
  levels: number;
  reason: string | null;
  /** Round trip from send to the first report of the request (ms), when known. */
  rttMs: number | null;
  at: number;
}

export interface NewOrderInput {
  side: Side;
  type: OrderType;
  price?: number;
  qty: number;
}

interface Pending {
  sentAt: number;
  side: Side;
  type: OrderType;
  price: number | null;
  qty: number;
}

export interface SessionOptions {
  /** WebSocket URL, or a function resolving it at connect time. */
  url: string | (() => string);
  socketFactory?: SocketFactory;
  now?: () => number;
  clock?: () => number;
}

const OPEN = 1;
/** A request with no report after this long is given up on (its entry is dropped). */
export const PENDING_TIMEOUT_MS = 10_000;
/** Give up on a socket that has not opened by then and retry. */
export const CONNECT_TIMEOUT_MS = 5_000;

export class OrderSession {
  state: SessionState = "idle";
  readonly orders = new Map<number, OwnOrder>();
  /** Newest first. */
  readonly executions: Execution[] = [];
  version = 0;

  private ws: WebSocketLike | null = null;
  private stopped = true;
  private attempt = 0;
  private retryTimer: ReturnType<typeof setTimeout> | null = null;
  private expiryTimer: ReturnType<typeof setInterval> | null = null;
  private openTimer: ReturnType<typeof setTimeout> | null = null;
  private nextClientId = 1;
  private nextExecId = 1;
  private readonly pendingNew = new Map<number, Pending>();
  /** Send times of cancels and amends still waiting, oldest first, per order id. */
  private readonly pendingOrderOps = new Map<number, number[]>();
  /**
   * Error replies not yet matched to a waiting request. An error names no request, and the
   * gateway sends it as soon as it reads the request while earlier ones may still be in the
   * engine, so it cannot be pinned to one entry when it arrives. Reports keep resolving the
   * entries of their own order; once the waiting entries are no more than these errors,
   * every one of them was answered by an error.
   */
  private unclaimedErrors = 0;
  private readonly ownEngineSeqs = new Set<number>();
  private readonly ownEngineSeqOrder: number[] = [];
  private readonly listeners = new Set<() => void>();
  private readonly factory: SocketFactory;
  private readonly now: () => number;
  private readonly clock: () => number;

  constructor(private readonly opts: SessionOptions) {
    this.factory = opts.socketFactory ?? ((url) => new WebSocket(url) as unknown as WebSocketLike);
    this.now = opts.now ?? (() => Date.now());
    this.clock = opts.clock ?? (() => (typeof performance !== "undefined" ? performance.now() : Date.now()));
  }

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    this.stopExpiry();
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
    this.orders.clear();
    this.forgetEngineSeqs();
    this.setState("idle");
  }

  onChange(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  /** True when an engine command with this sequence number was one we sent. */
  isOwnEngineSeq(seq: number): boolean {
    return this.ownEngineSeqs.has(seq);
  }

  openOrders(): OwnOrder[] {
    return [...this.orders.values()].sort((a, b) => b.bornAt - a.bornAt);
  }

  place(o: NewOrderInput): number | null {
    if (!this.canSend()) return null;
    const cid = this.nextClientId++;
    const msg: Record<string, unknown> = {
      type: "new_order",
      client_order_id: cid,
      side: o.side,
      order_type: o.type,
      qty: o.qty,
    };
    if (o.type === "limit") msg.price = o.price;
    this.pendingNew.set(cid, {
      sentAt: this.clock(),
      side: o.side,
      type: o.type,
      price: o.type === "limit" ? (o.price ?? null) : null,
      qty: o.qty,
    });
    this.ws!.send(JSON.stringify(msg));
    return cid;
  }

  cancel(orderId: number): boolean {
    if (!this.canSend()) return false;
    this.queueOrderOp(orderId);
    this.ws!.send(JSON.stringify({ type: "cancel", order_id: orderId }));
    return true;
  }

  amend(orderId: number, price: number | null, qty: number): boolean {
    if (!this.canSend()) return false;
    this.queueOrderOp(orderId);
    this.ws!.send(JSON.stringify({ type: "amend", order_id: orderId, price, qty }));
    return true;
  }

  /** Feed one server message (exposed for tests). */
  handle(msg: ServerMsg): void {
    if (msg.type === "exec_report") this.onReport(msg);
    else if (msg.type === "error") {
      this.unclaimedErrors++;
      this.settleErrors();
      this.note("rejected", msg.code);
    }
  }

  /** Forget requests that never got a report (called on a timer while connected). */
  expirePending(): void {
    const cut = this.clock() - PENDING_TIMEOUT_MS;
    let expired = 0;
    for (const [k, p] of this.pendingNew) {
      if (p.sentAt >= cut) continue;
      this.pendingNew.delete(k);
      expired++;
    }
    for (const [k, q] of this.pendingOrderOps) {
      while (q.length && q[0] < cut) {
        q.shift();
        expired++;
      }
      if (!q.length) this.pendingOrderOps.delete(k);
    }
    // Entries an error already answered expire without a note.
    const answered = Math.min(expired, this.unclaimedErrors);
    this.unclaimedErrors -= answered;
    expired -= answered;
    this.settleErrors();
    if (expired) this.note("note", `no reply from the gateway for ${expired} request${expired > 1 ? "s" : ""}`);
  }

  /** Number of requests still waiting for a first report (for tests and diagnostics). */
  pendingCount(): number {
    return Math.max(0, this.pendingEntries() - this.unclaimedErrors);
  }

  private pendingEntries(): number {
    let ops = 0;
    for (const q of this.pendingOrderOps.values()) ops += q.length;
    return this.pendingNew.size + ops;
  }

  /** Drop every waiting entry once the unmatched errors account for all of them. */
  private settleErrors(): void {
    if (this.unclaimedErrors === 0 || this.unclaimedErrors < this.pendingEntries()) return;
    this.pendingNew.clear();
    this.pendingOrderOps.clear();
    this.unclaimedErrors = 0;
  }

  private queueOrderOp(orderId: number): void {
    const q = this.pendingOrderOps.get(orderId);
    if (q) q.push(this.clock());
    else this.pendingOrderOps.set(orderId, [this.clock()]);
  }

  /** Resolve the oldest waiting cancel or amend of an order; returns its send time. */
  private takeOrderOp(orderId: number): number | undefined {
    const q = this.pendingOrderOps.get(orderId);
    const t = q?.shift();
    if (q && !q.length) this.pendingOrderOps.delete(orderId);
    return t;
  }

  private clearOpenTimer(): void {
    if (this.openTimer) clearTimeout(this.openTimer);
    this.openTimer = null;
  }

  private stopExpiry(): void {
    if (this.expiryTimer) clearInterval(this.expiryTimer);
    this.expiryTimer = null;
  }

  private canSend(): boolean {
    return !!this.ws && this.ws.readyState === OPEN && this.state === "live";
  }

  private connect(): void {
    if (this.stopped) return;
    this.setState("connecting");
    let ws: WebSocketLike;
    try {
      ws = this.factory(typeof this.opts.url === "function" ? this.opts.url() : this.opts.url);
    } catch {
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;
    // A socket that never opens (blocked by the browser, black-holed) never closes either.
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
    }, CONNECT_TIMEOUT_MS);
    ws.onopen = () => {
      this.clearOpenTimer();
      this.attempt = 0;
      this.stopExpiry();
      this.expiryTimer = setInterval(() => this.expirePending(), 2000);
      this.setState("live");
    };
    ws.onmessage = (ev) => {
      if (typeof ev.data !== "string") return;
      try {
        this.handle(JSON.parse(ev.data) as ServerMsg);
      } catch {
        /* not JSON */
      }
    };
    ws.onerror = () => {
      /* onclose follows */
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      this.stopExpiry();
      this.clearOpenTimer();
      if (this.orders.size) {
        this.orders.clear();
        this.note("note", "session dropped, open orders cancelled");
      }
      this.pendingNew.clear();
      this.pendingOrderOps.clear();
      this.unclaimedErrors = 0;
      this.forgetEngineSeqs();
      this.scheduleReconnect();
    };
  }

  private scheduleReconnect(): void {
    if (this.stopped) return;
    this.setState("offline");
    const delay = Math.min(5000, 250 * Math.pow(2, this.attempt)) * (0.5 + Math.random() * 0.5);
    this.attempt++;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      this.connect();
    }, delay);
  }

  private onReport(r: ExecReport): void {
    const now = this.now();
    let rtt: number | null = null;
    // Whether this report answers a request of this session, so its engine_seq is a
    // command we sent. Other reports carry someone else's command: a fill of a resting
    // order, or a self-trade cancel caused by another session of the same account.
    let answered = false;
    const pend = this.pendingNew.get(r.client_order_id);
    if (pend && (r.kind === "ack" || r.kind === "rejected") && (r.order_id === null || !this.orders.has(r.order_id))) {
      rtt = this.clock() - pend.sentAt;
      this.pendingNew.delete(r.client_order_id);
      answered = true;
    } else if (r.order_id !== null && this.pendingOrderOps.has(r.order_id) && (r.kind === "cancelled" || r.kind === "amended" || r.kind === "rejected")) {
      // Reports come in request order, so each one answers the oldest request on the order.
      rtt = this.clock() - this.takeOrderOp(r.order_id)!;
      answered = r.kind !== "cancelled" || r.reason === "user_requested";
    }
    if (answered && r.engine_seq) this.rememberEngineSeq(r.engine_seq);
    if (rtt !== null) this.settleErrors();

    const id = r.order_id;
    switch (r.kind) {
      case "ack": {
        if (id === null) break;
        // Market orders never rest, so only limit orders join the open list.
        if (r.price !== null) this.orders.set(id, {
          orderId: id,
          clientOrderId: r.client_order_id,
          side: r.side,
          price: r.price,
          qty: r.leaves_qty,
          filled: 0,
          leaves: r.leaves_qty,
          bornAt: now,
        });
        this.push({ kind: "ack", side: r.side, orderId: id, engineSeq: r.engine_seq, qty: r.leaves_qty, price: r.price, levels: 0, reason: null, rttMs: rtt, at: now });
        break;
      }
      case "partial_fill":
      case "fill": {
        const o = id !== null ? this.orders.get(id) : undefined;
        if (o) {
          o.filled += r.last_qty;
          o.leaves = r.leaves_qty;
          if (r.kind === "fill") this.orders.delete(o.orderId);
        }
        this.pushFill(r, now);
        break;
      }
      case "cancelled": {
        const o = id !== null ? this.orders.get(id) : undefined;
        if (id !== null) this.orders.delete(id);
        this.push({ kind: "cancelled", side: r.side, orderId: id, engineSeq: r.engine_seq, qty: o?.leaves ?? 0, price: r.price, levels: 0, reason: r.reason, rttMs: rtt, at: now });
        break;
      }
      case "amended": {
        const o = id !== null ? this.orders.get(id) : undefined;
        if (o) {
          if (r.price !== null) o.price = r.price;
          o.leaves = r.leaves_qty;
          o.qty = o.filled + r.leaves_qty;
        }
        this.push({ kind: "amended", side: r.side, orderId: id, engineSeq: r.engine_seq, qty: r.leaves_qty, price: r.price, levels: 0, reason: null, rttMs: rtt, at: now });
        break;
      }
      case "rejected":
        this.push({ kind: "rejected", side: r.side, orderId: id, engineSeq: r.engine_seq, qty: 0, price: null, levels: 0, reason: r.reason, rttMs: rtt, at: now });
        break;
    }
    this.bump();
  }

  /** Fills of one order from one engine command merge into one line (avg price, levels). */
  private pushFill(r: ExecReport, now: number): void {
    const head = this.executions[0];
    const price = r.price ?? 0;
    if (head && (head.kind === "fill" || head.kind === "partial_fill") && head.orderId === r.order_id && head.engineSeq === r.engine_seq) {
      const qty = head.qty + r.last_qty;
      head.price = ((head.price ?? 0) * head.qty + price * r.last_qty) / qty;
      head.qty = qty;
      head.levels += 1;
      head.kind = r.kind;
      head.at = now;
      return;
    }
    this.push({ kind: r.kind, side: r.side, orderId: r.order_id, engineSeq: r.engine_seq, qty: r.last_qty, price, levels: 1, reason: null, rttMs: null, at: now });
  }

  private note(kind: ExecKind, reason: string): void {
    this.push({ kind, side: null, orderId: null, engineSeq: 0, qty: 0, price: null, levels: 0, reason, rttMs: null, at: this.now() });
    this.bump();
  }

  private push(e: Omit<Execution, "id">): void {
    this.executions.unshift({ id: this.nextExecId++, ...e });
    if (this.executions.length > 24) this.executions.length = 24;
  }

  /** A new connection may meet a restarted gateway that issues the same sequence numbers again. */
  private forgetEngineSeqs(): void {
    this.ownEngineSeqs.clear();
    this.ownEngineSeqOrder.length = 0;
  }

  private rememberEngineSeq(seq: number): void {
    if (this.ownEngineSeqs.has(seq)) return;
    this.ownEngineSeqs.add(seq);
    this.ownEngineSeqOrder.push(seq);
    if (this.ownEngineSeqOrder.length > 512) this.ownEngineSeqs.delete(this.ownEngineSeqOrder.shift()!);
  }

  private setState(s: SessionState): void {
    if (this.state === s) return;
    this.state = s;
    this.bump();
  }

  private bump(): void {
    this.version++;
    for (const fn of this.listeners) fn();
  }
}
