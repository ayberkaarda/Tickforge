import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MarketFeed } from "./feed";
import { FakeSocket } from "@/test/fake-socket";

const snapshot = (seq: number) => ({
  type: "snapshot",
  seq,
  engine_seq: seq,
  bids: [
    { price: 99, qty: 10 },
    { price: 98, qty: 10 },
  ],
  asks: [
    { price: 101, qty: 5 },
    { price: 102, qty: 6 },
    { price: 103, qty: 7 },
    { price: 104, qty: 8 },
  ],
});

function setup(now = () => 1_000) {
  FakeSocket.all = [];
  const feed = new MarketFeed({ url: "ws://gw/ws", conflateMs: 50, socketFactory: FakeSocket.factory, now });
  feed.start();
  const ws = FakeSocket.last();
  ws.open();
  return { feed, ws };
}

describe("MarketFeed", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("subscribes with conflation and goes live on the snapshot", () => {
    const { feed, ws } = setup();
    expect(ws.url).toBe("ws://gw/ws");
    expect(ws.sent).toEqual([{ type: "subscribe", conflate_ms: 50 }]);
    expect(feed.state).toBe("connecting");
    ws.push(snapshot(40));
    expect(feed.state).toBe("live");
    expect(feed.book.seq).toBe(40);
    expect(feed.mid()).toBe(100);
  });

  it("applies contiguous conflated batches and records trades newest first", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(40));
    ws.push({
      type: "conflated",
      from_seq: 41,
      seq: 43,
      engine_seq: 50,
      levels: [{ side: "sell", price: 101, qty: 2 }],
      trades: [
        { seq: 41, engine_seq: 49, price: 101, qty: 1, aggressor: "buy" },
        { seq: 42, engine_seq: 50, price: 99, qty: 2, aggressor: "sell" },
      ],
      trades_omitted: 0,
    });
    expect(feed.book.seq).toBe(43);
    expect(feed.book.qtyAt("sell", 101)).toBe(2);
    expect(feed.tape.map((t) => t.price)).toEqual([99, 101]);
    expect(feed.lastPrice).toBe(99);
    expect(feed.openPrice).toBe(101);
    expect(feed.tradesInLast(1000)).toBe(2);
  });

  it("detects a gap, asks for a snapshot, ignores the feed until it arrives, then resumes", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(40));
    ws.sent.length = 0;
    ws.push({ type: "conflated", from_seq: 45, seq: 47, engine_seq: 60, levels: [{ side: "buy", price: 99, qty: 1 }], trades: [], trades_omitted: 0 });
    expect(feed.gaps).toBe(1);
    expect(feed.state).toBe("resyncing");
    expect(ws.sent).toEqual([{ type: "snapshot" }]);
    expect(feed.book.qtyAt("buy", 99)).toBe(10);

    // Anything before the new snapshot is dropped, even if it looks contiguous.
    ws.push({ type: "conflated", from_seq: 41, seq: 41, engine_seq: 61, levels: [{ side: "buy", price: 99, qty: 3 }], trades: [], trades_omitted: 0 });
    expect(feed.book.qtyAt("buy", 99)).toBe(10);

    ws.push({ ...snapshot(47), bids: [{ price: 99, qty: 1 }] });
    expect(feed.state).toBe("live");
    expect(feed.book.seq).toBe(47);
    ws.push({ type: "conflated", from_seq: 48, seq: 48, engine_seq: 62, levels: [{ side: "buy", price: 99, qty: 6 }], trades: [], trades_omitted: 0 });
    expect(feed.book.qtyAt("buy", 99)).toBe(6);
    expect(feed.gaps).toBe(1);
  });

  it("detects gaps on the raw stream too", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(10));
    ws.push({ type: "delta", seq: 11, engine_seq: 1, side: "buy", price: 97, qty: 1 });
    ws.push({ type: "trade", seq: 12, engine_seq: 2, price: 101, qty: 1, aggressor: "buy" });
    expect(feed.book.seq).toBe(12);
    ws.push({ type: "delta", seq: 14, engine_seq: 3, side: "buy", price: 96, qty: 1 });
    expect(feed.gaps).toBe(1);
    expect(feed.book.qtyAt("buy", 96)).toBe(0);
  });

  it("marks one taker crossing three or more levels as a sweep with what it took", () => {
    const { feed, ws } = setup(() => 5_000);
    ws.push(snapshot(40));
    ws.push({
      type: "conflated",
      from_seq: 41,
      seq: 47,
      engine_seq: 90,
      levels: [
        { side: "sell", price: 101, qty: 0 },
        { side: "sell", price: 102, qty: 0 },
        { side: "sell", price: 103, qty: 3 },
      ],
      trades: [
        { seq: 41, engine_seq: 90, price: 101, qty: 5, aggressor: "buy" },
        { seq: 43, engine_seq: 90, price: 102, qty: 6, aggressor: "buy" },
        { seq: 45, engine_seq: 90, price: 103, qty: 4, aggressor: "buy" },
      ],
      trades_omitted: 0,
    });
    const sw = feed.sweep!;
    expect(sw.side).toBe("buy");
    expect(sw.levels).toBe(3);
    expect(sw.qty).toBe(15);
    expect(sw.avg).toBeCloseTo((101 * 5 + 102 * 6 + 103 * 4) / 15);
    expect(sw.fills).toEqual([
      { price: 101, qty: 5, q0: 5 },
      { price: 102, qty: 6, q0: 6 },
      { price: 103, qty: 4, q0: 7 },
    ]);
    expect(sw.at).toBe(5_000);
    expect(feed.tape.every((t) => t.sweepId === sw.id)).toBe(true);
  });

  it("needs a sweep to be large next to recent taker orders", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(0));
    let seq = 0;
    const batch = (trades: Array<[number, number, number]>) => {
      const from = seq + 1;
      const ts = trades.map(([es, price, qty]) => ({ seq: ++seq, engine_seq: es, price, qty, aggressor: "buy" }));
      ws.push({ type: "conflated", from_seq: from, seq, engine_seq: seq, levels: [], trades: ts, trades_omitted: 0 });
    };
    // 40 ordinary takers of 4 to 10 lots.
    for (let i = 0; i < 40; i++) batch([[i + 1, 101, 4 + (i % 7)]]);
    // Thin levels: a 12-lot taker crosses three of them; ordinary, not a sweep.
    batch([
      [100, 101, 4],
      [100, 102, 4],
      [100, 103, 4],
    ]);
    expect(feed.sweep).toBeNull();
    // A whale of 90 lots through four levels is.
    batch([
      [101, 101, 20],
      [101, 102, 20],
      [101, 103, 25],
      [101, 104, 25],
    ]);
    expect(feed.sweep).toMatchObject({ qty: 90, levels: 4 });
  });

  it("centres on the last trade when a sweep empties one side", () => {
    const { feed, ws } = setup();
    ws.push({ type: "snapshot", seq: 1, engine_seq: 1, bids: [{ price: 99, qty: 4 }], asks: [{ price: 101, qty: 2 }] });
    expect(feed.center()).toEqual({ price: 100, kind: "mid" });
    ws.push({
      type: "conflated",
      from_seq: 2,
      seq: 3,
      engine_seq: 2,
      levels: [{ side: "sell", price: 101, qty: 0 }],
      trades: [{ seq: 2, engine_seq: 2, price: 101, qty: 2, aggressor: "buy" }],
      trades_omitted: 0,
    });
    expect(feed.mid()).toBeNull();
    expect(feed.center()).toEqual({ price: 101, kind: "last" });
  });

  it("does not call small trades a sweep", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(40));
    ws.push({
      type: "conflated",
      from_seq: 41,
      seq: 42,
      engine_seq: 70,
      levels: [],
      trades: [
        { seq: 41, engine_seq: 69, price: 101, qty: 1, aggressor: "buy" },
        { seq: 42, engine_seq: 70, price: 102, qty: 1, aggressor: "buy" },
      ],
      trades_omitted: 0,
    });
    expect(feed.sweep).toBeNull();
  });

  it("reconnects with backoff and resubscribes after the socket drops", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(40));
    ws.drop();
    expect(feed.state).toBe("offline");
    expect(FakeSocket.all).toHaveLength(1);
    vi.advanceTimersByTime(300);
    expect(FakeSocket.all).toHaveLength(2);
    const ws2 = FakeSocket.last();
    ws2.open();
    expect(ws2.sent).toEqual([{ type: "subscribe", conflate_ms: 50 }]);
    // Until the new snapshot arrives, the old book is not extended.
    ws2.push({ type: "conflated", from_seq: 41, seq: 41, engine_seq: 1, levels: [{ side: "buy", price: 99, qty: 2 }], trades: [], trades_omitted: 0 });
    expect(feed.book.qtyAt("buy", 99)).toBe(10);
    ws2.push(snapshot(80));
    expect(feed.state).toBe("live");
    expect(feed.reconnects).toBe(1);
  });

  it("gives up on a socket that never opens and retries", () => {
    FakeSocket.all = [];
    const feed = new MarketFeed({ url: "ws://gw/ws", socketFactory: FakeSocket.factory, connectTimeoutMs: 5_000 });
    feed.start();
    expect(feed.state).toBe("connecting");
    vi.advanceTimersByTime(4_999);
    expect(feed.state).toBe("connecting");
    vi.advanceTimersByTime(1);
    expect(feed.state).toBe("offline");
    vi.advanceTimersByTime(300);
    expect(FakeSocket.all).toHaveLength(2);
    FakeSocket.last().open();
    vi.advanceTimersByTime(10_000);
    expect(FakeSocket.all).toHaveLength(2);
    feed.stop();
  });

  it("backs off longer after repeated failures, capped", () => {
    const { feed, ws } = setup();
    ws.drop();
    for (let i = 0; i < 8; i++) {
      vi.advanceTimersByTime(5_000);
      FakeSocket.last().drop();
    }
    expect(feed.reconnects).toBe(9);
    feed.stop();
    const n = FakeSocket.all.length;
    vi.advanceTimersByTime(10_000);
    expect(FakeSocket.all.length).toBe(n);
  });
});
