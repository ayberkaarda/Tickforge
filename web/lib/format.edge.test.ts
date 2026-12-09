import { describe, expect, it } from "vitest";
import { parsePx, parseQty, px } from "./format";

const exact = (t: number) => `${Math.floor(t / 100)}.${String(t % 100).padStart(2, "0")}`;

describe("tick and lot formatting", () => {
  it("shows integer ticks without float drift across the whole price range", () => {
    for (let t = 1; t < 200_000; t++) expect(px(t)).toBe(exact(t));
    for (let t = 1_000_000_000 - 50_000; t <= 1_000_000_000; t++) expect(px(t)).toBe(exact(t));
  });

  it("round-trips displayed prices back to the same tick", () => {
    for (let t = 1; t < 200_000; t += 7) expect(parsePx(px(t))).toBe(t);
  });

  // Exposes a bug: non-digits are stripped, so a fractional or signed entry becomes a different size.
  it("does not turn a fractional or signed quantity into another integer", () => {
    expect(parseQty("1.5")).not.toBe(15);
    expect(parseQty("-5")).toBeNull();
    expect(parseQty("1e3")).not.toBe(13);
  });
});

describe("price input bounds", () => {
  it("rejects a price whose ticks are not a safe integer", () => {
    expect(parsePx("9".repeat(400))).toBeNull();
    expect(parsePx("9".repeat(20))).toBeNull();
    expect(parsePx("90071992547409.92")).toBeNull();
    expect(parsePx("90071992547409.90")).toBe(9_007_199_254_740_990);
  });
});
