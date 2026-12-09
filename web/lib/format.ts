// Number and time formatting. Prices travel as integer ticks; the terminal shows them
// in currency units with a fixed tick size.

export const TICK_SIZE = 0.01;
export const PRICE_DECIMALS = 2;

export function px(ticks: number): string {
  return (ticks * TICK_SIZE).toFixed(PRICE_DECIMALS);
}

/** Mid can fall between ticks, so it gets one more decimal. */
export function midPx(ticks: number): string {
  return (ticks * TICK_SIZE).toFixed(PRICE_DECIMALS + 1);
}

const PRICE_RE = new RegExp(String.raw`^\d+(?:\.\d{1,${PRICE_DECIMALS}})?$`);

/**
 * Parse a display price ("101.34") to ticks. Strict: digits with at most the tick's
 * decimals, above zero and a safe integer of ticks; anything else (signs, exponents,
 * extra decimals, a number too large to send exactly) is null.
 */
export function parsePx(text: string): number | null {
  const t = text.trim();
  if (!PRICE_RE.test(t)) return null;
  // Digits to ticks as a string, so no float rounding gets in the way.
  const [whole, frac = ""] = t.split(".");
  const ticks = Number(whole + frac.padEnd(PRICE_DECIMALS, "0"));
  return ticks > 0 && Number.isSafeInteger(ticks) ? ticks : null;
}

/** Parse a size in lots. Strict: a positive whole number of digits; anything else is null. */
export function parseQty(text: string): number | null {
  const t = text.trim();
  if (!/^\d+$/.test(t)) return null;
  const v = Number.parseInt(t, 10);
  return v > 0 && Number.isSafeInteger(v) ? v : null;
}

const int = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });

export function fmt(n: number): string {
  return int.format(Math.round(n));
}

/** Microseconds with one decimal below 100, none above. */
export function us(v: number): string {
  if (!Number.isFinite(v) || v <= 0) return "—";
  return v < 100 ? v.toFixed(1) : fmt(v);
}

export function rtt(ms: number): string {
  return ms < 10 ? `${ms.toFixed(1)} ms` : `${Math.round(ms)} ms`;
}

const pad = (n: number, w = 2) => String(n).padStart(w, "0");

/** mm:ss.mmm, the tape's clock. */
export function clockShort(ms: number): string {
  const d = new Date(ms);
  return `${pad(d.getMinutes())}:${pad(d.getSeconds())}.${pad(d.getMilliseconds(), 3)}`;
}

/** hh:mm:ss.mmm */
export function clockFull(ms: number): string {
  const d = new Date(ms);
  return `${pad(d.getHours())}:${clockShort(ms)}`;
}

export function age(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  return `${Math.floor(s / 3600)}h`;
}

const WORDS = ["no", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten"];

export function countWord(n: number): string {
  return WORDS[n] ?? fmt(n);
}

export function longDate(ms: number): string {
  return new Date(ms).toLocaleDateString("en-GB", { weekday: "long", day: "numeric", month: "long", year: "numeric" });
}
