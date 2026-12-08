// Depth chart: cumulative size 16 ticks either side of a smoothed mid. Bids solid, offers
// hatched, each tick coloured by the heat of its resting size; the sweep pours the taken
// stair white-hot and cools it along the ramp.

import type { BookLevel } from "../book";
import type { Sweep } from "../feed";
import { computeDepth, niceStep } from "../depth";
import { COLD_IRON, heat, levelHeat, mix, pour, POUR, rgb, WARMUP_MS } from "../heat";
import { fmt, px } from "../format";
import { diamond, ease, hatch, setDisplay, setMono, type Fonts, type Surface } from "./canvas";

export interface DepthInput {
  bids: readonly BookLevel[];
  asks: readonly BookLevel[];
  /** Centre of the window: the mid, or a fallback when one side is empty. */
  mid: number | null;
  /** Label for the centre line, e.g. "Mid 101.350". */
  midLabel: string;
  own: ReadonlyArray<{ price: number }>;
  sweep: Sweep | null;
  now: number;
  dt: number;
  reduce: boolean;
}

const SPAN = 16;
const L = 0;
const RM = 52;
const T = 22;
const B = 26;

export class DepthRenderer {
  private cx: number | null = null;
  private ym = 0;
  private qr = 0;
  private readonly dB = new Map<number, number>();
  private readonly dA = new Map<number, number>();
  private readonly dQ = new Map<number, number>();

  draw(s: Surface, f: Fonts, d: DepthInput): void {
    const { g, W, H, dpr } = s;
    g.clearRect(0, 0, W, H);
    const pw = W - L - RM;
    const ph = H - T - B;

    if (d.mid === null) {
      g.strokeStyle = "#e8e2d8";
      g.lineWidth = 1;
      g.beginPath();
      g.moveTo(L, T + ph + 0.5);
      g.lineTo(L + pw, T + ph + 0.5);
      g.stroke();
      setMono(g, f, 13);
      g.fillStyle = "#9a9287";
      g.textAlign = "center";
      g.textBaseline = "middle";
      g.fillText("Waiting for the book", L + pw / 2, T + ph / 2);
      return;
    }

    const k = d.reduce ? 1 : ease(0.2, d.dt);
    if (this.cx === null || Math.abs(d.mid - this.cx) > SPAN * 2) this.cx = d.mid;
    else this.cx += (d.mid - this.cx) * (d.reduce ? 1 : ease(0.06, d.dt));
    const cx = this.cx;

    const win = computeDepth(d.bids, d.asks, cx, SPAN);
    const { lo, hi } = win;
    const X = (p: number) => L + ((p - (cx - SPAN)) / (2 * SPAN)) * pw;

    let ymax = 1;
    for (const t of win.ticks) {
      const p = t.price;
      const b = this.step(this.dB, p, t.bidCum, k);
      const a = this.step(this.dA, p, t.askCum, k);
      this.step(this.dQ, p, t.qty, k);
      ymax = Math.max(ymax, b, a);
    }
    this.prune(lo, hi);
    const qmax = Math.max(1, win.maxQty);
    this.qr = this.qr ? this.qr + (qmax - this.qr) * (d.reduce ? 1 : ease(0.04, d.dt)) : qmax;
    this.ym = this.ym ? this.ym + (ymax * 1.08 - this.ym) * (d.reduce ? 1 : ease(0.04, d.dt)) : ymax * 1.08;
    const ym = this.ym;
    const Y = (v: number) => T + ph - (Math.min(v, ym) / ym) * ph;

    // Grid and y labels.
    const st = niceStep(ym, 4);
    setMono(g, f, 13);
    g.textBaseline = "middle";
    g.lineWidth = 1;
    for (let v = st; v < ym; v += st) {
      const y = Math.round(Y(v)) + 0.5;
      g.strokeStyle = "#24221f";
      g.beginPath();
      g.moveTo(L, y);
      g.lineTo(L + pw, y);
      g.stroke();
      g.fillStyle = "#9a9287";
      g.textAlign = "left";
      g.fillText(fmt(v), L + pw + 8, Y(v));
    }
    // x labels every 5 ticks.
    g.textAlign = "center";
    g.textBaseline = "top";
    for (let p = Math.ceil(lo / 5) * 5; p <= hi; p += 5) {
      const xx = X(p);
      if (xx > L + 24 && xx < L + pw - 24) {
        g.fillStyle = "#6f685f";
        g.fillRect(Math.round(xx), T + ph, 1, 5);
        g.fillStyle = "#9a9287";
        g.fillText(px(p), xx, T + ph + 8);
      }
    }

    g.save();
    g.beginPath();
    g.rect(L, 0, pw, H);
    g.clip();
    const pattern = hatch(g, dpr, 4, 1.6);
    const born = new Map<number, number>();
    for (const t of win.ticks) if (t.bornAt) born.set(t.price, t.bornAt);

    const side = (dm: Map<number, number>, from: number, to: number, dir: 1 | -1, isAsk: boolean) => {
      const path = new Path2D();
      let started = false;
      for (let q = from; dir > 0 ? q <= to : q >= to; q += dir) {
        const val = dm.get(q) ?? 0;
        if (val < 0.5) continue;
        const x0 = X(q - 0.5 * dir);
        const x1 = X(q + 0.5 * dir);
        const y = Y(val);
        const b = born.get(q);
        const warm = b ? Math.min(1, Math.max(0, (d.now - b) / WARMUP_MS)) : 1;
        const h = levelHeat(this.dQ.get(q) ?? 0, this.qr);
        g.fillStyle = rgb(mix(COLD_IRON, heat(h), warm));
        const xa = Math.min(x0, x1);
        const w = Math.abs(x1 - x0) + 0.5;
        g.fillRect(xa, y, w, T + ph - y);
        if (isAsk && pattern) {
          g.fillStyle = pattern;
          g.fillRect(xa, y, w, T + ph - y);
        }
        if (!started) {
          path.moveTo(x0, T + ph);
          path.lineTo(x0, y);
          started = true;
        } else path.lineTo(x0, y);
        path.lineTo(x1, y);
      }
      if (!started) return;
      g.strokeStyle = "#e8e2d8";
      g.lineWidth = isAsk ? 1.25 : 2;
      g.stroke(path);
      g.lineWidth = 1;
    };

    let bMax = lo;
    let aMin = hi;
    for (let p = hi; p >= lo; p--)
      if ((this.dB.get(p) ?? 0) >= 0.5) {
        bMax = p;
        break;
      }
    for (let p = lo; p <= hi; p++)
      if ((this.dA.get(p) ?? 0) >= 0.5) {
        aMin = p;
        break;
      }
    side(this.dB, bMax, lo, -1, false);
    side(this.dA, aMin, hi, 1, true);

    // The pour: what the sweep took, poured white-hot, cooled, quenched, gone.
    const sw = d.sweep;
    const age = sw ? d.now - sw.at : Infinity;
    if (sw && age < POUR.fadeTaken && sw.fills.length) {
      const al = age < POUR.done ? 1 : 1 - (age - POUR.done) / (POUR.fadeTaken - POUR.done);
      const dir = sw.side === "buy" ? 1 : -1;
      let run = 0;
      let topY = T + ph;
      const pts: Array<[number, number, number]> = [];
      for (const fl of sw.fills) {
        run += fl.qty;
        pts.push([X(fl.price - 0.5 * dir), X(fl.price + 0.5 * dir), Y(run)]);
        topY = Math.min(topY, Y(run));
      }
      const P = pour(age);
      const path = new Path2D();
      path.moveTo(pts[0][0], T + ph);
      for (const q of pts) {
        path.lineTo(q[0], q[2]);
        path.lineTo(q[1], q[2]);
      }
      path.lineTo(pts[pts.length - 1][1], T + ph);
      path.closePath();
      g.globalAlpha = Math.max(0, al);
      if (!d.reduce && P.g > 0) {
        g.shadowColor = rgb(P.c, 0.7 * P.g);
        g.shadowBlur = 22 * P.g;
      }
      g.fillStyle = rgb(P.c, 0.85);
      g.fill(path);
      g.shadowBlur = 0;
      g.strokeStyle = rgb(P.c);
      g.lineWidth = 1.5;
      g.stroke(path);

      const ex = pts[pts.length - 1][1];
      const mxx = X(d.mid);
      const ax = dir > 0 ? mxx - 14 : mxx + 14;
      const ay = T + 40;
      g.lineWidth = 1;
      g.beginPath();
      g.moveTo(ax + (dir > 0 ? 6 : -6), ay + 6);
      g.lineTo((pts[0][0] + ex) / 2, topY - 3);
      g.stroke();
      g.textAlign = dir > 0 ? "right" : "left";
      g.textBaseline = "bottom";
      setDisplay(g, f, 18, 700);
      const msg = `${fmt(sw.qty)} lots poured through ${sw.levels} levels`;
      g.lineJoin = "round";
      g.strokeStyle = "#0f0e0d";
      g.lineWidth = 5;
      g.strokeText(msg, ax, ay);
      g.fillStyle = rgb(P.c);
      g.fillText(msg, ax, ay);
      g.globalAlpha = 1;
    }

    const mx = X(d.mid);
    g.setLineDash([1, 3]);
    g.strokeStyle = "#9a9287";
    g.lineWidth = 1;
    g.beginPath();
    g.moveTo(Math.round(mx) + 0.5, T - 4);
    g.lineTo(Math.round(mx) + 0.5, T + ph);
    g.stroke();
    g.setLineDash([]);
    g.restore();

    g.strokeStyle = "#e8e2d8";
    g.lineWidth = 1;
    g.beginPath();
    g.moveTo(L, T + ph + 0.5);
    g.lineTo(L + pw, T + ph + 0.5);
    g.stroke();

    for (const o of d.own) {
      const ox = X(o.price);
      if (ox < L + 6 || ox > L + pw - 6) continue;
      diamond(g, ox, T + ph - 7, 4.5);
      g.lineJoin = "round";
      g.strokeStyle = "#0f0e0d";
      g.lineWidth = 2;
      g.stroke();
      g.fillStyle = "#e8e2d8";
      g.fill();
    }
    setMono(g, f, 13);
    g.textAlign = "center";
    g.textBaseline = "bottom";
    g.fillStyle = "#c9c2b7";
    g.fillText(d.midLabel, Math.min(Math.max(mx, L + 60), L + pw - 60), T - 6);
    setDisplay(g, f, 16, 700);
    g.lineJoin = "round";
    g.lineWidth = 4;
    g.strokeStyle = "#0f0e0d";
    g.fillStyle = "#9a9287";
    g.textAlign = "left";
    g.strokeText("BIDS", L + 2, T + 14);
    g.fillText("BIDS", L + 2, T + 14);
    g.textAlign = "right";
    g.strokeText("OFFERS", L + pw - 4, T + 14);
    g.fillText("OFFERS", L + pw - 4, T + 14);
  }

  private step(m: Map<number, number>, p: number, target: number, k: number): number {
    const cur = m.get(p);
    const v = cur === undefined ? target : cur + (target - cur) * k;
    m.set(p, v);
    return v;
  }

  private prune(lo: number, hi: number): void {
    if (this.dB.size < 400) return;
    for (const m of [this.dB, this.dA, this.dQ]) for (const p of m.keys()) if (p < lo - 8 || p > hi + 8) m.delete(p);
  }
}
