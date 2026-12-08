// Order book ladder, one side per canvas: price, size, heat bar, running total in 20px rows.
// Offers sit above the spread (best at the bottom), bids below (best at the top). Levels a
// sweep ate stay struck through as "taken" while the pour cools, then fade.

import type { BookLevel } from "../book";
import type { Sweep } from "../feed";
import type { Side } from "../protocol";
import { COLD_IRON, heat, levelHeat, mix, pour, POUR, rgb, WARMUP_MS } from "../heat";
import { fmt, px } from "../format";
import { diamond, ease, hatch, setMono, type Fonts, type Surface } from "./canvas";

export const ROW = 20;
const COL_PRICE = 62;
const COL_SIZE = 42;
const COL_TOTAL = 46;
const GAP = 8;

export interface LadderInput {
  side: Side;
  levels: readonly BookLevel[];
  /** Best price on the other side, to know which taken levels are still "free" to show. */
  oppositeBest: number | null;
  own: ReadonlySet<number>;
  sweep: Sweep | null;
  /** Largest size among the visible rows of both sides (heat and bar scale). */
  qmax: number;
  now: number;
  dt: number;
  reduce: boolean;
}

interface Item {
  price: number;
  level?: BookLevel;
  ghost?: { q0: number; i: number };
}

const FLASH_HOLD = 260;
const FLASH_FADE = 600;

export class LadderRenderer {
  private readonly widths = new Map<number, number>();

  /** Rows that fit the canvas height. */
  static rows(H: number): number {
    return Math.max(0, Math.floor(H / ROW));
  }

  draw(s: Surface, f: Fonts, d: LadderInput): void {
    const { g, W, H, dpr } = s;
    g.clearRect(0, 0, W, H);
    const n = LadderRenderer.rows(H);
    if (!n) return;
    const isAsk = d.side === "sell";

    const items: Item[] = d.levels.slice(0, n).map((l) => ({ price: l.price, level: l }));
    const sw = d.sweep;
    const age = sw ? d.now - sw.at : Infinity;
    // A buy sweep eats offers; a sell sweep eats bids.
    if (sw && age < POUR.fadeTaken && (sw.side === "buy") === isAsk) {
      const have = new Set(items.map((i) => i.price));
      sw.fills.forEach((fl, i) => {
        const free = d.oppositeBest === null || (isAsk ? fl.price > d.oppositeBest : fl.price < d.oppositeBest);
        if (!have.has(fl.price) && free) items.push({ price: fl.price, ghost: { q0: fl.q0, i } });
      });
      items.sort((a, b) => (isAsk ? a.price - b.price : b.price - a.price));
      items.length = Math.min(items.length, n);
    }

    const barX = COL_PRICE + GAP + COL_SIZE + GAP;
    const barW = Math.max(0, W - barX - GAP - COL_TOTAL);
    const k = d.reduce ? 1 : ease(1 - Math.pow(0.001, 1 / 15), d.dt); // ~250 ms to settle
    const pattern = isAsk ? hatch(g, dpr, 4, 2) : null;
    const seen = new Set<number>();
    let cum = 0;

    setMono(g, f, 13);
    g.textBaseline = "middle";

    items.forEach((it, i) => {
      const y = isAsk ? H - (i + 1) * ROW : i * ROW;
      const cy = y + ROW / 2 + 0.5;
      if (it.ghost) {
        const P = pour(age - it.ghost.i * 70);
        const col = rgb(P.c);
        const op = age > POUR.quench ? Math.max(0, 1 - (age - POUR.quench) / (POUR.fadeTaken - POUR.quench)) : 1;
        g.globalAlpha = op;
        g.fillStyle = col;
        g.textAlign = "right";
        g.fillText(px(it.price), COL_PRICE, cy);
        const q = fmt(it.ghost.q0);
        const qx = COL_PRICE + GAP + COL_SIZE;
        g.fillText(q, qx, cy);
        const tw = g.measureText(q).width;
        g.fillRect(qx - tw, Math.round(cy), tw, 1);
        g.fillText("taken", W, cy);
        g.globalAlpha = 1;
        return;
      }

      const l = it.level!;
      seen.add(l.price);
      cum += l.qty;
      const warm = l.bornAt ? Math.min(1, Math.max(0, (d.now - l.bornAt) / WARMUP_MS)) : 1;
      const h = levelHeat(l.qty, d.qmax);
      const c = mix(COLD_IRON, heat(h), warm);

      // Size-change flash: straw 22% for 260 ms, then fades out over 600 ms.
      const since = l.changedAt ? d.now - l.changedAt : Infinity;
      if (since < FLASH_HOLD + FLASH_FADE && !d.reduce) {
        const t = since < FLASH_HOLD ? 1 : 1 - easeOut((since - FLASH_HOLD) / FLASH_FADE);
        g.fillStyle = `rgba(255,196,107,${(0.22 * t).toFixed(3)})`;
        g.fillRect(COL_PRICE + GAP, y + 1, COL_SIZE, ROW - 2);
      } else if (since < FLASH_HOLD && d.reduce) {
        g.fillStyle = "rgba(255,196,107,0.22)";
        g.fillRect(COL_PRICE + GAP, y + 1, COL_SIZE, ROW - 2);
      }

      g.fillStyle = "#e8e2d8";
      g.textAlign = "right";
      g.fillText(px(l.price), COL_PRICE, cy);
      if (d.own.has(l.price)) {
        g.fillStyle = "#ffc46b";
        diamond(g, 5, cy - 0.5, 4);
        g.fill();
        g.fillStyle = "#e8e2d8";
      }
      g.fillText(fmt(l.qty), COL_PRICE + GAP + COL_SIZE, cy);
      g.fillStyle = "#9a9287";
      g.fillText(fmt(cum), W, cy);

      const target = d.qmax > 0 ? (Math.min(l.qty, d.qmax) / d.qmax) * barW : 0;
      const prev = this.widths.get(l.price);
      const w = prev === undefined ? target : prev + (target - prev) * k;
      this.widths.set(l.price, w);
      if (w >= 0.5) {
        const by = Math.round(y + (ROW - 9) / 2);
        if (!d.reduce && h > 0.62 && warm > 0.9) {
          g.shadowColor = rgb(c, 0.45);
          g.shadowBlur = 8;
        }
        g.fillStyle = rgb(c);
        g.fillRect(barX, by, w, 9);
        g.shadowBlur = 0;
        if (pattern) {
          g.fillStyle = pattern;
          g.fillRect(barX, by, w, 9);
        }
      }
    });

    if (this.widths.size > 200) for (const p of this.widths.keys()) if (!seen.has(p)) this.widths.delete(p);
  }
}

function easeOut(t: number): number {
  const x = Math.max(0, Math.min(1, t));
  return 1 - Math.pow(1 - x, 3);
}
