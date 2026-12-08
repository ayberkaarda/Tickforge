import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { OrderSession } from "./session";
import { FakeSocket } from "@/test/fake-socket";

const rep = (o: Record<string, unknown>) => ({
  type: "exec_report",
  kind: "ack",
  order_id: 1,
  client_order_id: 1,
  side: "buy",
  price: 100,
  last_qty: 0,
  leaves_qty: 10,
  reason: null,
  engine_seq: 1,
  ...o,
});

function setup() {
  FakeSocket.all = [];
  const s = new OrderSession({ url: "ws://gw/ws", socketFactory: FakeSocket.factory, now: () => 0, clock: () => 0 });
  s.start();
  const ws = FakeSocket.last();
  ws.open();
  return { s, ws };
}

describe("OrderSession edge cases", () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it("tracks partial fill, amend and final fill of one order", () => {
    const { s, ws } = setup();
    s.place({ side: "buy", type: "limit", price: 100, qty: 10 });
    ws.push(rep({}));
    ws.push(rep({ kind: "partial_fill", last_qty: 4, leaves_qty: 6, engine_seq: 2 }));
    ws.push(rep({ kind: "amended", price: 101, leaves_qty: 3, engine_seq: 3 }));
    const o = s.orders.get(1)!;
    expect([o.filled, o.leaves, o.qty, o.price]).toEqual([4, 3, 7, 101]);
    ws.push(rep({ kind: "fill", price: 101, last_qty: 3, leaves_qty: 0, engine_seq: 4 }));
    expect(s.orders.size).toBe(0);
  });

  it("does not resurrect an order from reports that arrive out of order or for unknown ids", () => {
    const { s, ws } = setup();
    ws.push(rep({ kind: "fill", order_id: 77, last_qty: 1, leaves_qty: 0 }));
    ws.push(rep({ kind: "cancelled", order_id: 78, leaves_qty: 0 }));
    ws.push(rep({ kind: "amended", order_id: 79, leaves_qty: 5 }));
    ws.push(rep({ kind: "rejected", order_id: null, price: null, leaves_qty: 0, reason: "invalid_qty" }));
    expect(s.orders.size).toBe(0);
    expect(s.executions.length).toBeLessThanOrEqual(24);
  });

  it("clears open orders when the socket drops and refuses to send while offline", () => {
    const { s, ws } = setup();
    ws.push(rep({}));
    expect(s.orders.size).toBe(1);
    ws.drop();
    expect(s.orders.size).toBe(0);
    expect(s.state).toBe("offline");
    expect(s.place({ side: "buy", type: "limit", price: 100, qty: 1 })).toBeNull();
    expect(s.cancel(1)).toBe(false);
  });

  it("keeps the execution list bounded", () => {
    const { s, ws } = setup();
    for (let i = 1; i <= 1000; i++) ws.push(rep({ order_id: i, client_order_id: i, engine_seq: i }));
    expect(s.executions.length).toBe(24);
  });
});
