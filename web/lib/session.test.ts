import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { OrderSession } from "./session";
import { FakeSocket } from "@/test/fake-socket";

const report = (kind: string, o: Record<string, unknown>) => ({
  type: "exec_report",
  kind,
  order_id: 17,
  client_order_id: 1,
  side: "buy",
  price: 100,
  last_qty: 0,
  leaves_qty: 10,
  reason: null,
  engine_seq: 5,
  ...o,
});

function setup() {
  FakeSocket.all = [];
  let t = 0;
  const s = new OrderSession({ url: "ws://gw/ws", socketFactory: FakeSocket.factory, now: () => 1_000, clock: () => (t += 2) });
  s.start();
  const ws = FakeSocket.last();
  ws.open();
  return { s, ws };
}

describe("OrderSession", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("sends limit and market orders with increasing client ids", () => {
    const { s, ws } = setup();
    expect(s.state).toBe("live");
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    s.place({ side: "sell", type: "market", qty: 3 });
    expect(ws.sent).toEqual([
      { type: "new_order", client_order_id: 1, side: "buy", order_type: "limit", qty: 10, price: 100 },
      { type: "new_order", client_order_id: 2, side: "sell", order_type: "market", qty: 3 },
    ]);
  });

  it("tracks an order from ack through partial fill to fill", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    ws.push(report("ack", {}));
    expect(s.openOrders()).toMatchObject([{ orderId: 17, price: 100, qty: 10, filled: 0, leaves: 10 }]);
    expect(s.executions[0]).toMatchObject({ kind: "ack", orderId: 17 });
    expect(s.executions[0].rttMs).toBeGreaterThan(0);
    expect(s.isOwnEngineSeq(5)).toBe(true);

    ws.push(report("partial_fill", { last_qty: 4, leaves_qty: 6, engine_seq: 9 }));
    expect(s.openOrders()[0]).toMatchObject({ filled: 4, leaves: 6 });
    ws.push(report("fill", { last_qty: 6, leaves_qty: 0, engine_seq: 12 }));
    expect(s.openOrders()).toEqual([]);
    expect(s.executions[0]).toMatchObject({ kind: "fill", qty: 6 });
  });

  it("counts only commands it started as its own, not a maker fill from someone else's sweep", () => {
    const { s, ws } = setup();
    s.place({ side: "sell", type: "limit", price: 101, qty: 10 });
    ws.push(report("ack", { side: "sell", price: 101, engine_seq: 5 }));
    expect(s.isOwnEngineSeq(5)).toBe(true);
    // Another account's buy sweeps through our resting sell: same engine_seq for both sides.
    ws.push(report("fill", { side: "sell", price: 101, last_qty: 10, leaves_qty: 0, engine_seq: 77 }));
    expect(s.isOwnEngineSeq(77)).toBe(false);
    expect(s.executions[0]).toMatchObject({ kind: "fill", qty: 10 });

    // Our own taker order: its ack and its fills share the command's engine_seq.
    s.place({ side: "buy", type: "market", qty: 9 });
    ws.push(report("ack", { order_id: 18, client_order_id: 2, price: null, leaves_qty: 9, engine_seq: 80 }));
    ws.push(report("fill", { order_id: 18, client_order_id: 2, price: 102, last_qty: 9, leaves_qty: 0, engine_seq: 80 }));
    expect(s.isOwnEngineSeq(80)).toBe(true);
  });

  it("does not own a command that only cancelled its resting order (self-trade prevention)", () => {
    const { s, ws } = setup();
    s.place({ side: "sell", type: "limit", price: 101, qty: 10 });
    ws.push(report("ack", { side: "sell", price: 101, engine_seq: 5 }));
    // Another session of the same account takes liquidity; our order is cancelled by its command.
    ws.push(report("cancelled", { side: "sell", price: 101, leaves_qty: 0, reason: "self_trade", engine_seq: 90 }));
    expect(s.isOwnEngineSeq(90)).toBe(false);
    // A rejection nobody asked for proves nothing either.
    ws.push(report("rejected", { order_id: 55, client_order_id: 42, reason: "price_band", engine_seq: 91 }));
    expect(s.isOwnEngineSeq(91)).toBe(false);
    // Our own cancel and amend do count.
    s.place({ side: "buy", type: "limit", price: 99, qty: 3 });
    ws.push(report("ack", { order_id: 18, client_order_id: 2, price: 99, leaves_qty: 3, engine_seq: 92 }));
    s.amend(18, 98, 3);
    ws.push(report("amended", { order_id: 18, client_order_id: 2, price: 98, leaves_qty: 3, engine_seq: 93 }));
    s.cancel(18);
    ws.push(report("cancelled", { order_id: 18, client_order_id: 2, price: 98, leaves_qty: 0, reason: "user_requested", engine_seq: 94 }));
    expect([92, 93, 94].map((q) => s.isOwnEngineSeq(q))).toEqual([true, true, true]);
  });

  it("second amend on the same order keeps its sweep as own", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 99, qty: 6 });
    ws.push(report("ack", { price: 99, leaves_qty: 6, engine_seq: 5 }));
    // Two amends in flight on one order: each report answers one of them, in order.
    s.amend(17, 98, 6);
    s.amend(17, 103, 6);
    ws.push(report("amended", { price: 98, leaves_qty: 6, engine_seq: 6 }));
    // The second amend crosses the spread and sweeps; its fills share its engine_seq.
    ws.push(report("amended", { price: 103, leaves_qty: 6, engine_seq: 7 }));
    ws.push(report("fill", { price: 101, last_qty: 6, leaves_qty: 0, engine_seq: 7 }));
    expect(s.isOwnEngineSeq(6)).toBe(true);
    expect(s.isOwnEngineSeq(7)).toBe(true);
    expect(s.executions.find((e) => e.kind === "amended" && e.engineSeq === 7)?.rttMs).toBeGreaterThan(0);
    expect(s.pendingCount()).toBe(0);
  });

  it("an error reply for one order does not take the pending amend of another", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 99, qty: 6 });
    ws.push(report("ack", { price: 99, leaves_qty: 6, engine_seq: 5 }));
    s.place({ side: "sell", type: "limit", price: 110, qty: 4 });
    ws.push(report("ack", { order_id: 18, client_order_id: 2, side: "sell", price: 110, leaves_qty: 4, engine_seq: 6 }));
    // Amend A, amend B, amend A again. The gateway refuses B at once (rate limited) while
    // A's first amend is still in the engine, so the error overtakes A's report.
    s.amend(17, 98, 6);
    s.amend(18, 111, 4);
    s.amend(17, 103, 6);
    ws.push({ type: "error", code: "rate_limited", message: "WebSocket rate limit exceeded" });
    ws.push(report("amended", { price: 98, leaves_qty: 6, engine_seq: 7 }));
    ws.push(report("amended", { price: 103, leaves_qty: 6, engine_seq: 8 }));
    ws.push(report("fill", { price: 101, last_qty: 6, leaves_qty: 0, engine_seq: 8 }));
    expect(s.isOwnEngineSeq(7)).toBe(true);
    expect(s.isOwnEngineSeq(8)).toBe(true);
    // B's request is the one the error answered: nothing is left waiting.
    expect(s.pendingCount()).toBe(0);
    expect(s.executions.some((e) => e.kind === "note")).toBe(false);
  });

  it("forgets which commands were its own when the session reconnects", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    ws.push(report("ack", {}));
    expect(s.isOwnEngineSeq(5)).toBe(true);
    // After a gateway crash, engine sequence numbers can be issued again (ADR 0005).
    ws.drop();
    expect(s.isOwnEngineSeq(5)).toBe(false);
  });

  it("merges one command's fills into one execution with an average price", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "market", qty: 9 });
    ws.push(report("ack", { price: null, leaves_qty: 9, engine_seq: 30 }));
    expect(s.openOrders()).toEqual([]);
    ws.push(report("partial_fill", { price: 101, last_qty: 4, leaves_qty: 5, engine_seq: 30 }));
    ws.push(report("partial_fill", { price: 102, last_qty: 2, leaves_qty: 3, engine_seq: 30 }));
    ws.push(report("fill", { price: 104, last_qty: 3, leaves_qty: 0, engine_seq: 30 }));
    expect(s.executions[0]).toMatchObject({ kind: "fill", qty: 9, levels: 3 });
    expect(s.executions[0].price).toBeCloseTo((101 * 4 + 102 * 2 + 104 * 3) / 9);
  });

  it("cancels and amends by order id", () => {
    const { s, ws } = setup();
    s.place({ side: "sell", type: "limit", price: 105, qty: 8 });
    ws.push(report("ack", { side: "sell", price: 105, leaves_qty: 8 }));
    s.amend(17, 104, 5);
    expect(ws.sent.at(-1)).toEqual({ type: "amend", order_id: 17, price: 104, qty: 5 });
    ws.push(report("amended", { side: "sell", price: 104, leaves_qty: 5 }));
    expect(s.openOrders()[0]).toMatchObject({ price: 104, leaves: 5, qty: 5 });
    s.cancel(17);
    expect(ws.sent.at(-1)).toEqual({ type: "cancel", order_id: 17 });
    ws.push(report("cancelled", { side: "sell", price: 104, leaves_qty: 0, reason: "user_requested" }));
    expect(s.openOrders()).toEqual([]);
    expect(s.executions[0]).toMatchObject({ kind: "cancelled", qty: 5 });
    expect(s.executions[0].rttMs).not.toBeNull();
  });

  it("records rejects with their reason", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    ws.push(report("rejected", { order_id: null, price: null, leaves_qty: 0, reason: "too_many_orders", engine_seq: 0 }));
    expect(s.executions[0]).toMatchObject({ kind: "rejected", reason: "too_many_orders" });
    expect(s.openOrders()).toEqual([]);
  });

  it("gives up on a socket that never opens and retries", () => {
    FakeSocket.all = [];
    const s = new OrderSession({ url: "ws://gw/ws", socketFactory: FakeSocket.factory });
    s.start();
    vi.advanceTimersByTime(5_000);
    expect(s.state).toBe("offline");
    vi.advanceTimersByTime(300);
    expect(FakeSocket.all).toHaveLength(2);
    s.stop();
  });

  it("resolves the oldest waiting request on an error reply", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    s.place({ side: "buy", type: "limit", price: 99, qty: 10 });
    expect(s.pendingCount()).toBe(2);
    ws.push({ type: "error", code: "rate_limited", message: "slow down" });
    expect(s.pendingCount()).toBe(1);
    expect(s.executions[0]).toMatchObject({ kind: "rejected", reason: "rate_limited" });
  });

  it("gives up on requests that never get a report", () => {
    FakeSocket.all = [];
    let t = 0;
    const s = new OrderSession({ url: "ws://gw/ws", socketFactory: FakeSocket.factory, now: () => 0, clock: () => t });
    s.start();
    FakeSocket.last().open();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    s.cancel(5);
    t = 5_000;
    vi.advanceTimersByTime(2_000);
    expect(s.pendingCount()).toBe(2);
    t = 11_000;
    vi.advanceTimersByTime(2_000);
    expect(s.pendingCount()).toBe(0);
    expect(s.executions[0].kind).toBe("note");
    s.stop();
  });

  it("drops open orders when the socket closes (the gateway cancels them) and reconnects", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    ws.push(report("ack", {}));
    ws.drop();
    expect(s.openOrders()).toEqual([]);
    expect(s.state).toBe("offline");
    expect(s.executions[0].kind).toBe("note");
    expect(s.place({ side: "buy", type: "limit", price: 100, qty: 1 })).toBeNull();
    vi.advanceTimersByTime(300);
    FakeSocket.last().open();
    expect(s.state).toBe("live");
  });
});
