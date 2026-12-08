// Market activity for local runs and end-to-end tests when the demo bots are not running:
// two makers quote a ladder around a random-walk fair value, takers send small market
// orders, and a whale market order sweeps five or six levels every `sweepEveryMs`.
// Runs under Node 22 (global WebSocket). CLI: node e2e/activity.ts [ws-url] [seconds]

type Side = "buy" | "sell";

interface Report {
  type: string;
  kind?: string;
  order_id?: number | null;
  client_order_id?: number;
  leaves_qty?: number;
}

class Client {
  private ws!: WebSocket;
  private cid = 1;
  readonly live = new Map<number, { side: Side; price: number; qty: number }>();
  private readonly pending = new Map<number, { side: Side; price: number; qty: number }>();

  private readonly url: string;

  constructor(url: string) {
    this.url = url;
  }

  open(): Promise<void> {
    return new Promise((resolve, reject) => {
      this.ws = new WebSocket(this.url);
      this.ws.onopen = () => resolve();
      this.ws.onerror = () => reject(new Error(`cannot open ${this.url}`));
      this.ws.onmessage = (ev) => this.onMessage(String(ev.data));
    });
  }

  close(): void {
    try {
      this.ws.close();
    } catch {
      /* closed */
    }
  }

  limit(side: Side, price: number, qty: number): void {
    const id = this.cid++;
    this.pending.set(id, { side, price, qty });
    this.send({ type: "new_order", client_order_id: id, side, order_type: "limit", price, qty });
  }

  market(side: Side, qty: number): void {
    this.send({ type: "new_order", client_order_id: this.cid++, side, order_type: "market", qty });
  }

  cancel(orderId: number): void {
    this.live.delete(orderId);
    this.send({ type: "cancel", order_id: orderId });
  }

  amend(orderId: number, qty: number): void {
    const o = this.live.get(orderId);
    if (o) o.qty = qty;
    this.send({ type: "amend", order_id: orderId, price: null, qty });
  }

  private send(m: unknown): void {
    if (this.ws.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(m));
  }

  private onMessage(text: string): void {
    let r: Report;
    try {
      r = JSON.parse(text) as Report;
    } catch {
      return;
    }
    if (r.type !== "exec_report" || r.order_id == null) return;
    if (r.kind === "ack") {
      const p = this.pending.get(r.client_order_id ?? -1);
      if (p) {
        this.pending.delete(r.client_order_id!);
        this.live.set(r.order_id, { ...p, qty: r.leaves_qty ?? p.qty });
      }
    } else if (r.kind === "fill" || r.kind === "cancelled") {
      this.live.delete(r.order_id);
    } else if (r.kind === "partial_fill") {
      const o = this.live.get(r.order_id);
      if (o) o.qty = r.leaves_qty ?? o.qty;
    }
  }
}

export interface ActivityOptions {
  wsUrl: string;
  centre?: number;
  sweepEveryMs?: number;
  firstSweepMs?: number;
  seed?: number;
}

export interface Activity {
  stop(): void;
  /** Send a whale market order now (returns the side). */
  sweep(side?: Side): Side;
}

export async function startActivity(opts: ActivityOptions): Promise<Activity> {
  let s = opts.seed ?? 4241;
  const R = () => {
    s = (s * 16807) % 2147483647;
    return (s - 1) / 2147483646;
  };
  const makers = [new Client(opts.wsUrl), new Client(opts.wsUrl)];
  const taker = new Client(opts.wsUrl);
  await Promise.all([...makers, taker].map((c) => c.open()));

  let fair = opts.centre ?? 10_137;
  let holdUntil = 0;
  let holdSide: Side | null = null;
  let sweeps = 0;
  const LEVELS = 22;
  const lq = (i: number) => Math.max(4, Math.round((60 + i * 14) * (0.55 + R() * 0.9)));

  const quote = () => {
    const now = Date.now();
    const bestBid = Math.round(fair) - 1;
    const bestAsk = Math.round(fair) + 1;
    makers.forEach((m, k) => {
      const want = new Map<string, number>();
      for (let i = k; i < LEVELS; i += 2) {
        if (!(holdSide === "sell" && now < holdUntil && i < 7)) want.set(`buy:${bestBid - i}`, lq(i));
        if (!(holdSide === "buy" && now < holdUntil && i < 7)) want.set(`sell:${bestAsk + i}`, lq(i));
      }
      const have = new Set<string>();
      for (const [id, o] of m.live) {
        const key = `${o.side}:${o.price}`;
        if (!want.has(key) || have.has(key)) m.cancel(id);
        else {
          have.add(key);
          if (R() < 0.08) m.amend(id, lq(Math.abs(o.price - fair)));
        }
      }
      for (const [key, qty] of want) {
        if (have.has(key)) continue;
        const [side, price] = key.split(":");
        m.limit(side as Side, Number(price), qty);
      }
    });
  };

  const sweep = (side?: Side): Side => {
    const sd: Side = side ?? (sweeps++ % 2 === 0 ? "buy" : "sell");
    const levels = 5 + Math.floor(R() * 2);
    let qty = 0;
    const resting = makers
      .flatMap((m) => [...m.live.values()])
      .filter((o) => o.side !== sd)
      .sort((a, b) => (sd === "buy" ? a.price - b.price : b.price - a.price));
    const prices = [...new Set(resting.map((o) => o.price))].slice(0, levels);
    for (const o of resting) if (prices.includes(o.price)) qty += o.qty;
    qty = Math.max(50, qty - Math.floor((resting.find((o) => o.price === prices[prices.length - 1])?.qty ?? 0) * 0.4));
    taker.market(sd, qty);
    holdSide = sd;
    holdUntil = Date.now() + 1400;
    return sd;
  };

  const timers: Array<ReturnType<typeof setInterval>> = [];
  timers.push(
    setInterval(() => {
      fair += (R() - 0.5) * 0.8 + (10_137 - fair) * 0.01;
      quote();
    }, 400),
  );
  timers.push(
    setInterval(() => {
      const n = R() < 0.3 ? 0 : R() < 0.7 ? 1 : R() < 0.9 ? 2 : 3;
      for (let j = 0; j < n; j++) taker.market(R() < 0.5 ? "buy" : "sell", 1 + Math.floor(R() * R() * 70));
    }, 200),
  );
  const every = opts.sweepEveryMs ?? 12_000;
  let sweepTimer: ReturnType<typeof setTimeout> | null = null;
  if (every > 0) {
    const loop = () => {
      sweep();
      sweepTimer = setTimeout(loop, every);
    };
    sweepTimer = setTimeout(loop, opts.firstSweepMs ?? every);
  }
  quote();

  return {
    sweep,
    stop() {
      timers.forEach(clearInterval);
      if (sweepTimer) clearTimeout(sweepTimer);
      [...makers, taker].forEach((c) => c.close());
    },
  };
}

/**
 * Send one whale market order sized to take the first `levels` price levels of the live
 * book (and part of the next), whoever is quoting them. Returns the quantity sent.
 */
export async function sweepBook(httpUrl: string, wsUrl: string, side: Side, levels = 5): Promise<number> {
  const res = await fetch(`${httpUrl.replace(/\/+$/, "")}/book?depth=${levels + 1}`);
  const book = (await res.json()) as { bids: Array<{ qty: number }>; asks: Array<{ qty: number }> };
  const ls = side === "buy" ? book.asks : book.bids;
  let qty = ls.slice(0, levels).reduce((a, l) => a + l.qty, 0);
  qty += Math.floor((ls[levels]?.qty ?? 0) * 0.3);
  if (qty <= 0) return 0;
  const c = new Client(wsUrl);
  await c.open();
  c.market(side, qty);
  await new Promise((r) => setTimeout(r, 300));
  c.close();
  return qty;
}

/** Orders per second the gateway reports right now. */
export async function ordersPerSec(httpUrl: string): Promise<number> {
  try {
    const res = await fetch(`${httpUrl.replace(/\/+$/, "")}/stats`);
    return ((await res.json()) as { orders_per_sec: number }).orders_per_sec;
  } catch {
    return 0;
  }
}

// CLI
const argv = typeof process !== "undefined" ? process.argv : [];
if (argv[1] && /activity\.ts$/.test(argv[1])) {
  const url = argv[2] ?? "ws://127.0.0.1:8080/ws";
  const secs = Number(argv[3] ?? "0");
  startActivity({ wsUrl: url }).then((a) => {
    console.log(`activity: driving ${url}${secs ? ` for ${secs}s` : ""}`);
    if (secs > 0)
      setTimeout(() => {
        a.stop();
        process.exit(0);
      }, secs * 1000);
  });
}
