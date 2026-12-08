// Canvas helpers shared by the depth chart and the ladder: DPR-aware sizing, fonts
// resolved from the CSS variables that next/font fills, and the offer hatch.

export interface Surface {
  g: CanvasRenderingContext2D;
  W: number;
  H: number;
  dpr: number;
}

/** Match the backing store to the element's CSS size times the device pixel ratio. */
export function sizeCanvas(c: HTMLCanvasElement): Surface | null {
  const W = c.clientWidth;
  const H = c.clientHeight;
  if (!W || !H) return null;
  const dpr = window.devicePixelRatio || 1;
  const bw = Math.round(W * dpr);
  const bh = Math.round(H * dpr);
  if (c.width !== bw || c.height !== bh) {
    c.width = bw;
    c.height = bh;
  }
  const g = c.getContext("2d");
  if (!g) return null;
  g.setTransform(dpr, 0, 0, dpr, 0, 0);
  return { g, W, H, dpr };
}

export interface Fonts {
  mono: string;
  display: string;
}

let cachedFonts: Fonts | null = null;

/** Font families as resolved by next/font, read once from the root's CSS variables. */
export function fonts(): Fonts {
  if (cachedFonts) return cachedFonts;
  const cs = getComputedStyle(document.documentElement);
  const mono = cs.getPropertyValue("--tf-font-mono").trim() || "ui-monospace, monospace";
  const display = cs.getPropertyValue("--tf-font-display").trim() || "Impact, sans-serif";
  cachedFonts = { mono, display };
  return cachedFonts;
}

export function setMono(g: CanvasRenderingContext2D, f: Fonts, size: number, weight = 400): void {
  g.font = `${weight} ${size}px ${f.mono}`;
  if ("fontStretch" in g) g.fontStretch = "semi-condensed";
}

export function setDisplay(g: CanvasRenderingContext2D, f: Fonts, size: number, weight = 700): void {
  g.font = `${weight} ${size}px ${f.display}`;
  if ("fontStretch" in g) g.fontStretch = "normal";
}

const hatches = new WeakMap<CanvasRenderingContext2D, Map<string, CanvasPattern>>();

/**
 * Soot stripes at 135° to lay over an offer's fill ("2px colour, 2px soot").
 * The tile is drawn at device resolution so the stripes stay crisp on any DPR.
 */
export function hatch(g: CanvasRenderingContext2D, dpr: number, period = 4, width = 2): CanvasPattern | null {
  const key = `${dpr}:${period}:${width}`;
  let byKey = hatches.get(g);
  if (!byKey) {
    byKey = new Map();
    hatches.set(g, byKey);
  }
  const hit = byKey.get(key);
  if (hit) return hit;
  const s = Math.max(1, Math.round(period * dpr));
  const tile = document.createElement("canvas");
  tile.width = s;
  tile.height = s;
  const x = tile.getContext("2d");
  if (!x) return null;
  x.strokeStyle = "#0f0e0d";
  x.lineWidth = (width * dpr) / Math.SQRT2;
  x.lineCap = "square";
  x.beginPath();
  for (const o of [-s, 0, s]) {
    x.moveTo(o, s);
    x.lineTo(o + s, 0);
  }
  x.stroke();
  const p = g.createPattern(tile, "repeat");
  if (!p) return null;
  p.setTransform(new DOMMatrix().scale(1 / dpr));
  byKey.set(key, p);
  return p;
}

/** The own-order mark (◆) as a path, so it looks the same in every face. */
export function diamond(g: CanvasRenderingContext2D, x: number, y: number, r: number): void {
  g.beginPath();
  g.moveTo(x, y - r);
  g.lineTo(x + r, y);
  g.lineTo(x, y + r);
  g.lineTo(x - r, y);
  g.closePath();
}

/** Frame-rate independent easing factor: `perFrame` at 60 fps, scaled to `dtMs`. */
export function ease(perFrame: number, dtMs: number): number {
  return 1 - Math.pow(1 - perFrame, Math.max(0, dtMs) / (1000 / 60));
}
