// Depth chart data transform: cumulative resting size at every tick in a window
// around the mid. Bids accumulate from the best bid down, offers from the best offer up.

export interface DepthLevelInput {
  price: number;
  qty: number;
  bornAt?: number;
}

export interface DepthTick {
  price: number;
  /** Cumulative bid size at this price and better (0 above the best bid). */
  bidCum: number;
  /** Cumulative offer size at this price and better (0 below the best offer). */
  askCum: number;
  /** Resting size at exactly this price (either side). */
  qty: number;
  side: "buy" | "sell" | null;
  bornAt: number;
}

export interface DepthWindow {
  lo: number;
  hi: number;
  ticks: DepthTick[];
  /** Largest cumulative value in the window (for the y scale). */
  maxCum: number;
  /** Largest single-level size in the window (for heat). */
  maxQty: number;
}

/** Window bounds for `span` ticks either side of `center`, with one tick of bleed. */
export function depthBounds(center: number, span: number): { lo: number; hi: number } {
  return { lo: Math.floor(center - span) - 1, hi: Math.ceil(center + span) + 1 };
}

/**
 * @param bids best (highest) first
 * @param asks best (lowest) first
 */
export function computeDepth(
  bids: readonly DepthLevelInput[],
  asks: readonly DepthLevelInput[],
  center: number,
  span: number,
): DepthWindow {
  const { lo, hi } = depthBounds(center, span);
  const n = hi - lo + 1;
  const ticks: DepthTick[] = new Array(n);
  for (let i = 0; i < n; i++) ticks[i] = { price: lo + i, bidCum: 0, askCum: 0, qty: 0, side: null, bornAt: 0 };

  let cum = 0;
  let j = 0;
  if (bids.length) {
    for (let p = Math.min(bids[0].price, hi); p >= lo; p--) {
      while (j < bids.length && bids[j].price >= p) {
        cum += bids[j].qty;
        if (bids[j].price === p) {
          const t = ticks[p - lo];
          t.qty = bids[j].qty;
          t.side = "buy";
          t.bornAt = bids[j].bornAt ?? 0;
        }
        j++;
      }
      ticks[p - lo].bidCum = cum;
    }
  }
  cum = 0;
  j = 0;
  if (asks.length) {
    for (let p = Math.max(asks[0].price, lo); p <= hi; p++) {
      while (j < asks.length && asks[j].price <= p) {
        cum += asks[j].qty;
        if (asks[j].price === p) {
          const t = ticks[p - lo];
          t.qty = asks[j].qty;
          t.side = "sell";
          t.bornAt = asks[j].bornAt ?? 0;
        }
        j++;
      }
      ticks[p - lo].askCum = cum;
    }
  }

  let maxCum = 0;
  let maxQty = 0;
  for (const t of ticks) {
    maxCum = Math.max(maxCum, t.bidCum, t.askCum);
    maxQty = Math.max(maxQty, t.qty);
  }
  return { lo, hi, ticks, maxCum, maxQty };
}

/** A "nice" axis step (1, 2, 2.5, 5 x 10^k) giving about `count` gridlines up to `max`. */
export function niceStep(max: number, count = 4): number {
  if (!(max > 0)) return 1;
  const raw = max / count;
  const mag = Math.pow(10, Math.floor(Math.log10(raw)));
  for (const m of [1, 2, 2.5, 5, 10]) if (m * mag >= raw) return Math.max(1, m * mag);
  return 10 * mag;
}
