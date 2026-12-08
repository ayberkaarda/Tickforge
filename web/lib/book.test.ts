import { describe, expect, it } from "vitest";
import { OrderBook } from "./book";

const snap = (seq: number) => ({
  seq,
  engine_seq: seq,
  bids: [
    { price: 99, qty: 4 },
    { price: 98, qty: 6 },
  ],
  asks: [
    { price: 101, qty: 3 },
    { price: 102, qty: 5 },
  ],
});

describe("OrderBook", () => {
  it("loads a snapshot best first on both sides", () => {
    const b = new OrderBook();
    expect(b.ready).toBe(false);
    b.applySnapshot({ seq: 7, engine_seq: 3, bids: [{ price: 98, qty: 6 }, { price: 99, qty: 4 }], asks: [{ price: 102, qty: 5 }, { price: 101, qty: 3 }] });
    expect(b.ready).toBe(true);
    expect(b.seq).toBe(7);
    expect(b.bestBid()).toBe(99);
    expect(b.bestAsk()).toBe(101);
    expect(b.toSnapshot()).toEqual({ bids: snap(0).bids, asks: snap(0).asks });
  });

  it("applies contiguous deltas, removes levels at qty 0 and marks new levels", () => {
    const b = new OrderBook();
    b.applySnapshot(snap(10));
    expect(b.applyDelta({ seq: 11, engine_seq: 11, side: "sell", price: 101, qty: 0 }, 1000)).toBe("applied");
    expect(b.applyDelta({ seq: 12, engine_seq: 12, side: "buy", price: 100, qty: 2 }, 2000)).toBe("applied");
    expect(b.applyDelta({ seq: 13, engine_seq: 13, side: "buy", price: 98, qty: 9 }, 3000)).toBe("applied");
    expect(b.seq).toBe(13);
    expect(b.bestAsk()).toBe(102);
    expect(b.bestBid()).toBe(100);
    const bids = b.levels("buy");
    expect(bids.map((l) => [l.price, l.qty])).toEqual([
      [100, 2],
      [99, 4],
      [98, 9],
    ]);
    expect(bids[0].bornAt).toBe(2000);
    expect(bids[2].changedAt).toBe(3000);
    expect(bids[2].bornAt).toBe(0);
  });

  it("ignores stale messages and reports a gap on a hole in the sequence", () => {
    const b = new OrderBook();
    b.applySnapshot(snap(10));
    expect(b.applyDelta({ seq: 9, engine_seq: 9, side: "buy", price: 99, qty: 1 })).toBe("stale");
    expect(b.applyDelta({ seq: 10, engine_seq: 10, side: "buy", price: 99, qty: 1 })).toBe("stale");
    expect(b.qtyAt("buy", 99)).toBe(4);
    expect(b.applyDelta({ seq: 12, engine_seq: 12, side: "buy", price: 99, qty: 1 })).toBe("gap");
    expect(b.seq).toBe(10);
    expect(b.qtyAt("buy", 99)).toBe(4);
  });

  it("needs a snapshot before anything else", () => {
    const b = new OrderBook();
    expect(b.applyDelta({ seq: 1, engine_seq: 1, side: "buy", price: 99, qty: 1 })).toBe("no-snapshot");
    expect(b.applyConflated({ from_seq: 1, seq: 2, engine_seq: 2, levels: [] })).toBe("no-snapshot");
  });

  it("applies conflated batches only when from_seq follows the book", () => {
    const b = new OrderBook();
    b.applySnapshot(snap(10));
    const batch = {
      from_seq: 11,
      seq: 15,
      engine_seq: 15,
      levels: [
        { side: "sell" as const, price: 101, qty: 0 },
        { side: "sell" as const, price: 103, qty: 8 },
      ],
    };
    expect(b.applyConflated(batch)).toBe("applied");
    expect(b.seq).toBe(15);
    expect(b.toSnapshot().asks).toEqual([
      { price: 102, qty: 5 },
      { price: 103, qty: 8 },
    ]);
    expect(b.applyConflated({ ...batch, from_seq: 12, seq: 15 })).toBe("stale");
    expect(b.applyConflated({ from_seq: 17, seq: 20, engine_seq: 20, levels: [] })).toBe("gap");
    expect(b.seq).toBe(15);
  });

  it("ends at the same book from raw deltas or the equivalent conflated batch", () => {
    const raw = new OrderBook();
    const con = new OrderBook();
    raw.applySnapshot(snap(0));
    con.applySnapshot(snap(0));
    const deltas = [
      { side: "buy" as const, price: 100, qty: 5 },
      { side: "buy" as const, price: 100, qty: 3 },
      { side: "sell" as const, price: 101, qty: 0 },
      { side: "sell" as const, price: 104, qty: 2 },
      { side: "buy" as const, price: 98, qty: 0 },
    ];
    deltas.forEach((d, i) => raw.applyDelta({ seq: i + 1, engine_seq: i + 1, ...d }));
    const last = new Map<string, (typeof deltas)[number]>();
    for (const d of deltas) last.set(`${d.side}:${d.price}`, d);
    con.applyConflated({ from_seq: 1, seq: deltas.length, engine_seq: deltas.length, levels: [...last.values()] });
    expect(con.toSnapshot()).toEqual(raw.toSnapshot());
    expect(con.seq).toBe(raw.seq);
  });

  it("treats a quote re-placed soon after removal as the same level, a later one as new", () => {
    const b = new OrderBook();
    b.applySnapshot(snap(10));
    b.applyDelta({ seq: 11, engine_seq: 11, side: "buy", price: 99, qty: 0 }, 1_000);
    b.applyDelta({ seq: 12, engine_seq: 12, side: "buy", price: 99, qty: 5 }, 1_400);
    expect(b.levels("buy")[0].bornAt).toBe(0);
    b.applyDelta({ seq: 13, engine_seq: 13, side: "buy", price: 99, qty: 0 }, 2_000);
    b.applyDelta({ seq: 14, engine_seq: 14, side: "buy", price: 99, qty: 5 }, 9_000);
    expect(b.levels("buy")[0].bornAt).toBe(9_000);
    b.markBorn("buy", 98, 9_500);
    expect(b.levels("buy")[1].bornAt).toBe(9_500);
  });

  it("bumps its version on every change so renderers can skip idle frames", () => {
    const b = new OrderBook();
    const v0 = b.version;
    b.applySnapshot(snap(1));
    b.applyDelta({ seq: 2, engine_seq: 2, side: "buy", price: 97, qty: 1 });
    expect(b.version).toBeGreaterThan(v0 + 1);
  });
});
