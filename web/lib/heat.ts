// Heat ramp and the sweep "pour" colour curve from the design spec.
// Heat is the only data colour and always means an amount.

export type RGB = readonly [number, number, number];

const RAMP: ReadonlyArray<readonly [number, RGB]> = [
  [0, [46, 42, 38]],
  [0.18, [92, 32, 18]],
  [0.38, [158, 42, 20]],
  [0.58, [214, 74, 28]],
  [0.78, [247, 140, 44]],
  [0.92, [255, 196, 107]],
  [1, [255, 238, 204]],
];

export const COLD_IRON: RGB = [60, 56, 52];
export const STEEL: RGB = [232, 226, 216];
export const ASH: RGB = [154, 146, 135];
export const QUENCH: RGB = [143, 166, 184];
export const WHITE_HOT: RGB = [255, 244, 222];

/** Pour timeline (ms after the sweep), from the spec's motion table. */
export const POUR = { hot: 280, cool: 1500, ash: 2300, quench: 3000, done: 4200, fadeTaken: 5000, story: 6500 } as const;
export const WARMUP_MS = 1600;

export function heat(h: number): RGB {
  const x = Math.max(0, Math.min(1, h));
  for (let i = 1; i < RAMP.length; i++) {
    const [p1, c1] = RAMP[i];
    if (x <= p1) {
      const [p0, c0] = RAMP[i - 1];
      return mix(c0, c1, (x - p0) / (p1 - p0));
    }
  }
  return RAMP[RAMP.length - 1][1];
}

/** Heat of a level: h = (size / largest visible size) ^ 0.8. */
export function levelHeat(qty: number, maxQty: number): number {
  if (maxQty <= 0) return 0;
  return Math.pow(Math.min(1, qty / maxQty), 0.8);
}

export function mix(a: RGB, b: RGB, f: number): RGB {
  const t = Math.max(0, Math.min(1, f));
  return [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t];
}

export function rgb(c: RGB, alpha = 1): string {
  return `rgba(${Math.round(c[0])},${Math.round(c[1])},${Math.round(c[2])},${alpha})`;
}

/** Colour and glow (0..1) of something poured `age` ms ago. */
export function pour(age: number): { c: RGB; g: number } {
  if (age < 0) return { c: STEEL, g: 0 };
  if (age < POUR.hot) return { c: WHITE_HOT, g: 1 };
  if (age < POUR.cool) {
    const f = (age - POUR.hot) / (POUR.cool - POUR.hot);
    return { c: heat(1 - 0.55 * f), g: 1 - 0.6 * f };
  }
  if (age < POUR.ash) {
    const f = (age - POUR.cool) / (POUR.ash - POUR.cool);
    return { c: mix(heat(0.45), ASH, f), g: 0.4 * (1 - f) };
  }
  if (age < POUR.quench) return { c: mix(ASH, QUENCH, (age - POUR.ash) / (POUR.quench - POUR.ash)), g: 0 };
  if (age < POUR.done) return { c: mix(QUENCH, STEEL, (age - POUR.quench) / (POUR.done - POUR.quench)), g: 0 };
  return { c: STEEL, g: 0 };
}

/** Colour of a level that appeared `age` ms ago: cold iron warming to its heat colour. */
export function warmed(h: number, age: number): RGB {
  return mix(COLD_IRON, heat(h), age / WARMUP_MS);
}
