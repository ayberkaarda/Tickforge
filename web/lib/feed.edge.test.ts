import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MarketFeed } from "./feed";
import { FakeSocket } from "@/test/fake-socket";

const snapshot = (seq: number) => ({
  type: "snapshot",
  seq,
  engine_seq: seq,
  bids: [{ price: 99, qty: 10 }],
  asks: [{ price: 101, qty: 5 }],
});
const batch = (from: number, to: number, trades: Array<{ seq: number; price?: number }> = []) => ({
  type: "conflated",
  from_seq: from,
  seq: to,
  engine_seq: to,
  levels: [{ side: "buy", price: 99, qty: to }],
  trades: trades.map((t) => ({ seq: t.seq, engine_seq: t.seq, price: t.price ?? 101, qty: 1, aggressor: "buy" })),
  trades_omitted: 0,
});

let clock = 1_000;
function setup(opts: Partial<ConstructorParameters<typeof MarketFeed>[0]> = {}) {
  FakeSocket.all = [];
  const feed = new MarketFeed({ url: "ws://gw/ws", socketFactory: FakeSocket.factory, now: () => clock, ...opts });
  feed.start();
  const ws = FakeSocket.last();
  ws.open();
  return { feed, ws };
}

describe("MarketFeed edge cases", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    clock = 1_000;
  });
  afterEach(() => vi.useRealTimers());

  it("treats an overlapping batch as a gap and does not apply any part of it", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(10));
    ws.push(batch(9, 12));
    expect(feed.gaps).toBe(1);
    expect(feed.book.seq).toBe(10);
    expect(feed.book.qtyAt("buy", 99)).toBe(10);
  });

  it("asks for one snapshot per gap, however many messages arrive while resyncing", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(10));
    ws.sent.length = 0;
    for (let i = 0; i < 50; i++) ws.push(batch(20 + i, 20 + i));
    expect(ws.sent).toEqual([{ type: "snapshot" }]);
    expect(feed.gaps).toBe(1);
  });

  it("drops duplicates and stale batches without counting a gap", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(10));
    ws.push(batch(11, 12));
    ws.push(batch(11, 12));
    ws.push(batch(5, 8));
    expect(feed.gaps).toBe(0);
    expect(feed.book.seq).toBe(12);
  });

  it("ignores malformed and unknown frames", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(10));
    ws.onmessage?.({ data: "not json" });
    ws.onmessage?.({ data: new ArrayBuffer(4) });
    ws.push({ type: "pong" });
    ws.push({ type: "error", code: "rate_limited" });
    expect(feed.state).toBe("live");
    expect(feed.book.seq).toBe(10);
  });

  it("keeps the tape and the trade-rate window bounded over a long run", () => {
    const { feed, ws } = setup({ tapeSize: 64 });
    ws.push(snapshot(0));
    let seq = 0;
    for (let i = 0; i < 5_000; i++) {
      clock += 10;
      const from = seq + 1;
      ws.push(batch(from, from + 1, [{ seq: from }, { seq: from + 1 }]));
      seq = from + 1;
      if (i % 20 === 0) feed.tradesInLast(1000);
    }
    expect(feed.tape.length).toBe(64);
    expect(feed.tradesInLast(1000)).toBeLessThanOrEqual(2 * 101);
  });

  it("backs off on repeated drops, caps the delay, and resets after a snapshot", () => {
    const { feed } = setup({ backoffMinMs: 100, backoffMaxMs: 1_000 });
    for (let i = 0; i < 12; i++) {
      const before = FakeSocket.all.length;
      FakeSocket.last().drop();
      expect(feed.state).toBe("offline");
      vi.advanceTimersByTime(999);
      vi.advanceTimersByTime(1);
      expect(FakeSocket.all.length).toBe(before + 1);
    }
    FakeSocket.last().open();
    FakeSocket.last().push(snapshot(1));
    const before = FakeSocket.all.length;
    FakeSocket.last().drop();
    vi.advanceTimersByTime(100);
    expect(FakeSocket.all.length).toBe(before + 1);
  });

  it("retries with backoff when the gateway refuses the subscription, and says why", () => {
    const { feed, ws } = setup({ backoffMinMs: 100, backoffMaxMs: 1_000 });
    expect(ws.sent).toEqual([{ type: "subscribe", conflate_ms: 50 }]);
    ws.push({ type: "error", code: "subscription_limit", message: "market-data subscriber limit reached" });
    expect(feed.state).toBe("offline");
    expect(feed.rejected).toBe("subscription_limit");

    // Still full on the next try: the delay grows.
    vi.advanceTimersByTime(100);
    expect(FakeSocket.all).toHaveLength(2);
    FakeSocket.last().open();
    expect(FakeSocket.last().sent).toEqual([{ type: "subscribe", conflate_ms: 50 }]);
    FakeSocket.last().push({ type: "error", code: "subscription_limit", message: "market-data subscriber limit reached" });
    expect(feed.state).toBe("offline");

    // A slot frees up: the next subscribe gets its snapshot without a page reload.
    vi.advanceTimersByTime(200);
    expect(FakeSocket.all).toHaveLength(3);
    FakeSocket.last().open();
    FakeSocket.last().push(snapshot(1));
    expect(feed.state).toBe("live");
    expect(feed.rejected).toBeNull();
    feed.stop();
  });

  it("retries when the snapshot it asked for after a gap is refused", () => {
    const { feed, ws } = setup({ backoffMinMs: 100, backoffMaxMs: 1_000 });
    ws.push(snapshot(10));
    ws.push(batch(20, 20));
    expect(feed.state).toBe("resyncing");
    ws.push({ type: "error", code: "rate_limited", message: "snapshot rate limit exceeded" });
    expect(feed.state).toBe("offline");
    expect(feed.rejected).toBe("rate_limited");
    vi.advanceTimersByTime(100);
    expect(FakeSocket.all).toHaveLength(2);
    FakeSocket.last().open();
    FakeSocket.last().push(snapshot(30));
    expect(feed.state).toBe("live");
    expect(feed.rejected).toBeNull();
    feed.stop();
  });

  it("opens no socket after stop, even with a retry pending, and unsubscribed listeners stay quiet", () => {
    const { feed, ws } = setup();
    const fn = vi.fn();
    const off = feed.onChange(fn);
    off();
    ws.drop();
    const n = FakeSocket.all.length;
    feed.stop();
    vi.advanceTimersByTime(60_000);
    expect(FakeSocket.all.length).toBe(n);
    expect(fn).not.toHaveBeenCalled();
  });

  // Exposes a bug: after a gateway restart the feed sequence starts again, the old tape is
  // kept, and trades are keyed by seq in the tape view, so keys collide.
  it("keeps tape keys unique when the gateway restarts its sequence", () => {
    const { feed, ws } = setup();
    ws.push(snapshot(0));
    ws.push(batch(1, 2, [{ seq: 1 }, { seq: 2 }]));
    ws.drop();
    vi.advanceTimersByTime(10_000);
    const ws2 = FakeSocket.last();
    ws2.open();
    ws2.push(snapshot(0));
    ws2.push(batch(1, 2, [{ seq: 1 }, { seq: 2 }]));
    const seqs = feed.tape.map((t) => t.seq);
    expect(new Set(seqs).size).toBe(seqs.length);
  });
});
