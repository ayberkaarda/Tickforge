// Recorded comparisons for the latency lab, derived only from the load-harness rows in
// lib/benchmarks.ts: the book before the P5 optimisation against the one after it, and the
// same book measured closed loop against open loop.

import { BENCH, loadtestScenarios, type LoadtestRow } from "./benchmarks";
import { octaveAxis, type LogAxis } from "./latency";

export const RANKS = [
  { key: "p50", label: "p50" },
  { key: "p99", label: "p99" },
  { key: "p999", label: "p99.9" },
  { key: "max", label: "max" },
] as const satisfies ReadonlyArray<{ key: keyof LoadtestRow; label: string }>;

export interface Pair {
  label: string;
  /** Before (baseline book) or closed loop. */
  a: number;
  /** After (dense book) or open loop. */
  b: number;
}

const pairs = (a: LoadtestRow, b: LoadtestRow): Pair[] => RANKS.map((r) => ({ label: r.label, a: a[r.key], b: b[r.key] }));

/** One group per load-harness scenario: each percentile, baseline book then dense book. */
export function beforeAfter(rows: readonly LoadtestRow[] = BENCH.loadtest) {
  return loadtestScenarios(rows).map((s) => ({ mode: s.mode, idle: s.idle, pairs: pairs(s.baseline, s.dense) }));
}

/**
 * Per book, the closed-loop row against the open-loop row with the same idle strategy:
 * each percentile, closed then open. Books without both rows are left out.
 */
export function closedVsOpen(rows: readonly LoadtestRow[] = BENCH.loadtest, idle = "busy-spin") {
  const out: Array<{ book: LoadtestRow["book"]; closed: LoadtestRow; open: LoadtestRow; pairs: Pair[] }> = [];
  for (const book of ["baseline", "dense"] as const) {
    const closed = rows.find((r) => r.book === book && r.idle === idle && r.mode.startsWith("closed"));
    const open = rows.find((r) => r.book === book && r.idle === idle && r.mode.startsWith("open"));
    if (closed && open) out.push({ book, closed, open, pairs: pairs(closed, open) });
  }
  return out;
}

/** One log2 axis for every recorded percentile, so both panels read on the same scale. */
export function recordedAxis(rows: readonly LoadtestRow[] = BENCH.loadtest): LogAxis {
  return octaveAxis(rows.flatMap((r) => RANKS.map((k) => r[k.key])), 6);
}

/** "19.7×" for how many times `b` is `a`, from 1.05 up; null when it is not larger. */
export function hiddenRatio(p: Pair): string | null {
  const x = p.b / p.a;
  return x >= 1.05 ? `${x.toFixed(x < 10 ? 1 : 0)}×` : null;
}
