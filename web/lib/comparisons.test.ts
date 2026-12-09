import { describe, expect, it } from "vitest";
import { BENCH } from "./benchmarks";
import { beforeAfter, closedVsOpen, hiddenRatio, recordedAxis } from "./comparisons";
import { logPos } from "./latency";

describe("before and after", () => {
  it("pairs every scenario's baseline row with its dense row, per percentile", () => {
    const g = beforeAfter();
    expect(g).toHaveLength(3);
    expect(g[0].pairs.map((p) => p.label)).toEqual(["p50", "p99", "p99.9", "max"]);
    const closed = BENCH.loadtest.filter((r) => r.mode.startsWith("closed"));
    expect(g[0].pairs[0]).toEqual({ label: "p50", a: closed[0].p50, b: closed[1].p50 });
    expect(g[0].pairs[2]).toEqual({ label: "p99.9", a: closed[0].p999, b: closed[1].p999 });
  });
});

describe("coordinated omission", () => {
  it("compares closed and open loop for the same book and idle strategy", () => {
    const books = closedVsOpen();
    expect(books.map((b) => b.book)).toEqual(["baseline", "dense"]);
    for (const b of books) {
      expect(b.closed.book).toBe(b.book);
      expect(b.open.book).toBe(b.book);
      expect(b.closed.idle).toBe("busy-spin");
      expect(b.open.idle).toBe("busy-spin");
      expect(b.closed.mode).toMatch(/^closed/);
      expect(b.open.mode).toMatch(/^open/);
    }
    expect(books[0].pairs[2]).toEqual({ label: "p99.9", a: 147.2, b: 2904.06 });
  });

  it("leaves out a book that lacks either row", () => {
    const rows = BENCH.loadtest.filter((r) => !(r.book === "dense" && r.mode.startsWith("open")));
    expect(closedVsOpen(rows).map((b) => b.book)).toEqual(["baseline"]);
  });

  it("states the ratio only where the open loop sees more", () => {
    expect(hiddenRatio({ label: "p99.9", a: 147.2, b: 2904.06 })).toBe("20×");
    expect(hiddenRatio({ label: "p99.9", a: 552.96, b: 3186.69 })).toBe("5.8×");
    expect(hiddenRatio({ label: "p50", a: 68.22, b: 0.9 })).toBeNull();
    expect(hiddenRatio({ label: "p50", a: 1, b: 1.02 })).toBeNull();
  });
});

describe("recorded axis", () => {
  it("holds every recorded percentile on whole octaves", () => {
    const ax = recordedAxis();
    for (const r of BENCH.loadtest)
      for (const v of [r.p50, r.p99, r.p999, r.max]) {
        expect(logPos(v, ax)).toBeGreaterThan(0);
        expect(logPos(v, ax)).toBeLessThan(1);
      }
    expect(Number.isInteger(Math.log2(ax.lo))).toBe(true);
    expect(Number.isInteger(Math.log2(ax.hi))).toBe(true);
  });
});
