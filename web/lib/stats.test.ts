import { describe, expect, it } from "vitest";
import { compact, gaugeScale, latencyAxis, latencyShape } from "./stats";

describe("stats helpers", () => {
  it("scales the gauge to the peak with headroom", () => {
    expect(gaugeScale(0)).toBe(100);
    expect(gaugeScale(180_000)).toBe(250_000);
    expect(gaugeScale(240_000)).toBe(500_000);
    expect(compact(250_000 * 0.4)).toBe("100k");
  });

  it("covers the percentiles with at least six octaves", () => {
    expect(latencyAxis(1.8, 34)).toEqual({ lo: 0.5, hi: 64 });
    const a = latencyAxis(50, 1500);
    expect(a.lo).toBeLessThanOrEqual(25);
    expect(a.hi).toBeGreaterThanOrEqual(1500);
    expect(Math.log2(a.hi / a.lo)).toBeGreaterThanOrEqual(6);
  });

  it("draws a shape that peaks near p50 and stays empty past max", () => {
    const l = { count: 1_000_000, p50_us: 2, p99_us: 6.6, p999_us: 14, max_us: 34 };
    const bars = latencyShape(l, 0.5, 64, 24);
    expect(bars).toHaveLength(24);
    expect(Math.max(...bars.map((b) => b.h))).toBe(1);
    const peak = bars.findIndex((b) => b.h === 1);
    expect(bars[peak].v0).toBeLessThan(2.1);
    expect(bars.filter((b) => b.v0 > 34).every((b) => b.h === 0)).toBe(true);
  });
});
