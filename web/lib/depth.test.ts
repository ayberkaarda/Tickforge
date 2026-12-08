import { describe, expect, it } from "vitest";
import { computeDepth, depthBounds, niceStep } from "./depth";

const bids = [
  { price: 99, qty: 4 },
  { price: 97, qty: 6, bornAt: 1234 },
  { price: 90, qty: 100 },
];
const asks = [
  { price: 101, qty: 3 },
  { price: 102, qty: 5 },
  { price: 110, qty: 50 },
];

describe("computeDepth", () => {
  it("covers span ticks either side of the centre plus one tick of bleed", () => {
    expect(depthBounds(100, 3)).toEqual({ lo: 96, hi: 104 });
    expect(depthBounds(100.5, 3)).toEqual({ lo: 96, hi: 105 });
    const w = computeDepth(bids, asks, 100, 3);
    expect(w.ticks.map((t) => t.price)).toEqual([96, 97, 98, 99, 100, 101, 102, 103, 104]);
  });

  it("accumulates bids from the best bid down and offers from the best offer up", () => {
    const w = computeDepth(bids, asks, 100, 3);
    const at = (p: number) => w.ticks.find((t) => t.price === p)!;
    expect([96, 97, 98, 99, 100].map((p) => at(p).bidCum)).toEqual([10, 10, 4, 4, 0]);
    expect([100, 101, 102, 103, 104].map((p) => at(p).askCum)).toEqual([0, 3, 8, 8, 8]);
    expect(at(99).bidCum).toBe(4);
    expect(at(101).bidCum).toBe(0);
    expect(at(99).askCum).toBe(0);
  });

  it("keeps per-level size, side and birth time for heat and warm-up", () => {
    const w = computeDepth(bids, asks, 100, 3);
    const at = (p: number) => w.ticks.find((t) => t.price === p)!;
    expect(at(97)).toMatchObject({ qty: 6, side: "buy", bornAt: 1234 });
    expect(at(102)).toMatchObject({ qty: 5, side: "sell", bornAt: 0 });
    expect(at(98)).toMatchObject({ qty: 0, side: null });
    expect(w.maxQty).toBe(6);
    expect(w.maxCum).toBe(10);
  });

  it("counts levels beyond the window into the cumulative total when the centre lags", () => {
    // Centre far below the book: every bid is above the window, so all of it is already cumulated.
    const w = computeDepth(bids, asks, 80, 3);
    expect(w.ticks.every((t) => t.bidCum === 110)).toBe(true);
    expect(w.ticks.every((t) => t.askCum === 0)).toBe(true);
  });

  it("handles an empty book", () => {
    const w = computeDepth([], [], 100, 16);
    expect(w.maxCum).toBe(0);
    expect(w.ticks).toHaveLength(35);
  });
});

describe("niceStep", () => {
  it("picks 1, 2, 2.5 or 5 times a power of ten", () => {
    expect(niceStep(3000, 4)).toBe(1000);
    expect(niceStep(1800, 4)).toBe(500);
    expect(niceStep(900, 4)).toBe(250);
    expect(niceStep(7, 4)).toBe(2);
    expect(niceStep(0, 4)).toBe(1);
  });
});
