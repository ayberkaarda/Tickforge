// The latency lab's data: a poller for the gateway's GET /latency (through the web server's
// proxy) and the pure geometry its charts are drawn from (log2 µs axis, log10 counts, the
// percentile ladder, the per-second series and the ring dials).

import { fmt, us } from "./format";
import type { LatencyBucket, LatencyHistogram, LatencyLab, LatencyPoint, LatencyRank } from "./protocol";

export type LabState = "connecting" | "live" | "offline";

/** Polls /latency once a second and remembers the window before the current one. */
export class LabPoller {
  latest: LatencyLab | null = null;
  /** The completed window that the current `latest.window` replaced, once one has turned over. */
  previous: LatencyHistogram | null = null;
  ok = false;
  /** Wall time of the last good response. */
  lastOkAt = 0;
  /** True once a request has finished, good or not. */
  settled = false;
  version = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private ctrl: AbortController | null = null;
  /** Bumped by every start and stop, so a request from an older run cannot reschedule. */
  private gen = 0;
  private running = false;
  /** When the current window was first seen, to tell apart two windows with the same content. */
  private windowSince = 0;
  private readonly listeners = new Set<() => void>();

  constructor(
    private readonly url = "/api/gateway/latency",
    private readonly intervalMs = 1000,
  ) {}

  get state(): LabState {
    if (!this.settled) return "connecting";
    return this.ok ? "live" : "offline";
  }

  onChange(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  start(): void {
    if (this.running) return;
    this.running = true;
    void this.tick(++this.gen);
  }

  stop(): void {
    this.running = false;
    this.gen++;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    this.ctrl?.abort();
  }

  /**
   * Takes one response: keeps it and, when the window turned over, the one it replaced. The
   * gateway gives a window no id, so a turnover shows as new content; two windows with the
   * same content (idle ones are all empty) are told apart by time instead: once a whole
   * window and a poll have passed on the same content, the window has turned over.
   */
  accept(lab: LatencyLab, now = Date.now()): void {
    const span = lab.window_s * 1000;
    if (!this.latest) {
      this.windowSince = now;
    } else if (!sameHistogram(this.latest.window, lab.window)) {
      this.previous = this.latest.window;
      this.windowSince = now;
    } else if (span > 0 && now - this.windowSince >= span + this.intervalMs) {
      this.previous = this.latest.window;
      this.windowSince += span * Math.floor((now - this.windowSince) / span);
    }
    this.latest = lab;
    this.ok = true;
    this.lastOkAt = now;
    this.settled = true;
  }

  private async tick(gen: number): Promise<void> {
    this.ctrl = new AbortController();
    try {
      const res = await fetch(this.url, { cache: "no-store", signal: this.ctrl.signal });
      if (!res.ok) throw new Error(String(res.status));
      const lab = (await res.json()) as LatencyLab;
      if (gen !== this.gen) return;
      this.accept(lab);
    } catch {
      if (gen !== this.gen) return;
      this.ok = false;
      this.settled = true;
    }
    this.version++;
    for (const fn of this.listeners) fn();
    if (gen === this.gen) this.timer = setTimeout(() => void this.tick(gen), this.intervalMs);
  }
}

/** Whether two window snapshots are the same completed window (it turns over every window_s). */
export function sameHistogram(a: LatencyHistogram, b: LatencyHistogram): boolean {
  if (a.count !== b.count || a.min_us !== b.min_us || a.mean_us !== b.mean_us) return false;
  if (a.buckets.length !== b.buckets.length) return false;
  return a.buckets.every((x, i) => x.index === b.buckets[i].index && x.count === b.buckets[i].count);
}

// ---- log2 µs axis ----------------------------------------------------------------

/** A log2 axis in µs between two powers of two. */
export interface LogAxis {
  lo: number;
  hi: number;
}

/**
 * Whole octaves covering every positive value, at least `minOctaves` wide: widened upward
 * first, then downward, so the data keeps its place as the axis grows.
 */
export function octaveAxis(values: readonly number[], minOctaves = 6): LogAxis {
  const v = values.filter((x) => Number.isFinite(x) && x > 0);
  if (!v.length) return { lo: 1, hi: Math.pow(2, minOctaves) };
  let lo = Math.pow(2, Math.floor(Math.log2(Math.min(...v))));
  let hi = Math.pow(2, Math.ceil(Math.log2(Math.max(...v))));
  if (hi <= lo) hi = lo * 2;
  let up = true;
  while (Math.log2(hi / lo) < minOctaves - 1e-9) {
    if (up) hi *= 2;
    else lo /= 2;
    up = !up;
  }
  return { lo, hi };
}

/** Position of `v` on the axis, 0 at `lo` to 1 at `hi`, clamped. */
export function logPos(v: number, ax: LogAxis): number {
  if (!(v > 0)) return 0;
  const p = Math.log2(v / ax.lo) / Math.log2(ax.hi / ax.lo);
  return Math.max(0, Math.min(1, p));
}

/** Octave ticks from `lo` to `hi`, every one or every n-th so at most `maxTicks` remain. */
export function octaveTicks(ax: LogAxis, maxTicks: number): number[] {
  const n = Math.round(Math.log2(ax.hi / ax.lo));
  const step = Math.max(1, Math.ceil(n / Math.max(1, maxTicks - 1)));
  const out: number[] = [];
  for (let i = 0; i <= n; i += step) out.push(ax.lo * Math.pow(2, i));
  return out;
}

/** Tick label for a power of two in µs, the way the terminal's latency panel prints them. */
export function octaveLabel(v: number): string {
  if (v >= 1024 * 1024) return `${+(v / (1024 * 1024)).toFixed(1)}M`;
  if (v >= 1024) return `${+(v / 1024).toFixed(1)}k`;
  if (v >= 1) return fmt(v);
  return String(+v.toFixed(3));
}

// ---- log10 count axis ------------------------------------------------------------

/** Exponent of the smallest power of ten that holds `max` (at least 1, i.e. 10). */
export function decadeTop(max: number): number {
  return Math.max(1, Math.ceil(Math.log10(Math.max(1, max)) - 1e-9));
}

/**
 * Height of a count, 0 to 1, on a log10 axis up to 10^top. The axis starts half a count
 * below 1 so a bucket holding a single sample still shows.
 */
export function countPos(count: number, top: number): number {
  if (!(count > 0)) return 0;
  const floor = Math.log10(0.5);
  return Math.max(0, Math.min(1, (Math.log10(count) - floor) / (top - floor)));
}

/** "1", "10", "1k", "100k", "1M": a decade's label. */
export function decadeLabel(exp: number): string {
  const v = Math.pow(10, exp);
  if (v >= 1e6) return `${v / 1e6}M`;
  if (v >= 1e3) return `${v / 1e3}k`;
  return String(v);
}

// ---- histogram geometry ----------------------------------------------------------

export interface Bar {
  x0: number;
  x1: number;
  /** Height, 0 to 1. */
  h: number;
  b: LatencyBucket;
}

export function histBars(buckets: readonly LatencyBucket[], ax: LogAxis, top: number): Bar[] {
  return buckets.map((b) => ({ x0: logPos(b.lo_us, ax), x1: logPos(b.hi_us, ax), h: countPos(b.count, top), b }));
}

/**
 * Outline of a histogram as a step path in unit space (x and y 0 to 1, y up), one closed
 * run per group of adjacent buckets, for drawing the previous window over the current one.
 */
export function outlineRuns(buckets: readonly LatencyBucket[], ax: LogAxis, top: number): Array<Array<[number, number]>> {
  const runs: Array<Array<[number, number]>> = [];
  let run: Array<[number, number]> | null = null;
  let lastIndex = -2;
  for (const b of buckets) {
    const x0 = logPos(b.lo_us, ax);
    const x1 = logPos(b.hi_us, ax);
    const h = countPos(b.count, top);
    if (!run || b.index !== lastIndex + 1) {
      if (run) run.push([run[run.length - 1][0], 0]);
      run = [[x0, 0]];
      runs.push(run);
    }
    run.push([x0, h], [x1, h]);
    lastIndex = b.index;
  }
  if (run) run.push([run[run.length - 1][0], 0]);
  return runs;
}

/** The largest bucket count among the histograms, for a shared count axis. */
export function maxCount(...hists: Array<LatencyHistogram | null | undefined>): number {
  let m = 0;
  for (const h of hists) for (const b of h?.buckets ?? []) m = Math.max(m, b.count);
  return m;
}

/** Every latency a histogram spans: bucket edges and ladder ranks. */
export function histExtent(h: LatencyHistogram | null | undefined): number[] {
  if (!h) return [];
  const out: number[] = [];
  for (const b of h.buckets) out.push(b.lo_us, b.hi_us);
  for (const r of h.ladder) out.push(r.us);
  return out;
}

// ---- percentile ladder -----------------------------------------------------------

/** "61 slower", "1 slower", "none slower". */
export function slowerText(n: number): string {
  return n > 0 ? `${fmt(n)} slower` : "none slower";
}

export interface LadderStep {
  rank: LatencyRank;
  /** Position on the axis, 0 to 1. */
  x: number;
  /** Label to the left of the step when it would run past the right edge. */
  flip: boolean;
}

/** The text of a ladder step: "p99", "7,283 µs", "61 slower". */
export function stepText(r: LatencyRank): [string, string, string] {
  return [r.label, `${us(r.us)} µs`, r.label === "max" ? "slowest" : slowerText(r.slower)];
}

/**
 * The ladder hung under the histogram's axis, slowest rank nearest the axis: one row per
 * rank at its latency, the label on whichever side has room (`labelFrac` gives a label's
 * width as a fraction of the axis).
 */
export function ladderSteps(ladder: readonly LatencyRank[], ax: LogAxis, labelFrac: (r: LatencyRank) => number): LadderStep[] {
  return [...ladder].reverse().map((rank) => {
    const x = logPos(rank.us, ax);
    const f = labelFrac(rank);
    // Right of the step when it fits, else left; with no room either side, the roomier one.
    return { rank, x, flip: x + f > 1 && (x - f >= 0 || x > 0.5) };
  });
}

/** One rank by label, if present. */
export function rank(h: LatencyHistogram | null | undefined, label: string): LatencyRank | undefined {
  return h?.ladder.find((r) => r.label === label);
}

// ---- per-second series -----------------------------------------------------------

export type SeriesKey = "p50_us" | "p99_us" | "p999_us";

/** Runs of consecutive busy seconds for one percentile; an idle second breaks the line. */
export function seriesRuns(series: readonly LatencyPoint[], key: SeriesKey): Array<Array<{ t: number; v: number }>> {
  const runs: Array<Array<{ t: number; v: number }>> = [];
  let run: Array<{ t: number; v: number }> | null = null;
  let lastT = -Infinity;
  for (const p of series) {
    const v = p[key];
    const busy = p.count > 0 && v > 0;
    // A gap of more than 1.5 s means seconds are missing: break there too.
    if (!busy || p.t_ms - lastT > 1500) run = null;
    if (busy) {
      if (!run) {
        run = [];
        runs.push(run);
      }
      run.push({ t: p.t_ms, v });
    }
    lastT = p.t_ms;
  }
  return runs;
}

/** Time span drawn: `seconds` seconds ending at the newest point. */
export function seriesSpan(series: readonly LatencyPoint[], seconds = 120): { t0: number; t1: number } | null {
  if (!series.length) return null;
  const t1 = series[series.length - 1].t_ms;
  return { t0: t1 - seconds * 1000, t1 };
}

/** Log2 axis for the series: p50 to p99.9 of the busy seconds, at least four octaves. */
export function seriesAxis(series: readonly LatencyPoint[]): LogAxis {
  const v: number[] = [];
  for (const p of series) if (p.count > 0) v.push(p.p50_us, p.p99_us, p.p999_us);
  return octaveAxis(v, 4);
}

// ---- ring dials ------------------------------------------------------------------

export const DIAL_SEGMENTS = 64;

/** Lit segments for an occupancy: any occupancy lights at least one, a full ring all of them. */
export function litSegments(n: number, capacity: number, segments = DIAL_SEGMENTS): number {
  if (!(n > 0) || !(capacity > 0)) return 0;
  return Math.min(segments, Math.max(1, Math.ceil((n / capacity) * segments - 1e-9)));
}

/** "0%", "<0.01%", "1.88%", "100%". */
export function occupancyPct(n: number, capacity: number): string {
  if (!(capacity > 0) || !(n > 0)) return "0%";
  const p = (n / capacity) * 100;
  if (p < 0.01) return "<0.01%";
  if (p >= 100) return "100%";
  return `${+p.toFixed(p < 10 ? 2 : 1)}%`;
}

// ---- lead ------------------------------------------------------------------------

export interface LabLead {
  kicker: string;
  headline: string;
  deck: string;
}

const DECK =
  "Gateway accept to the command's last engine event, the same service time the Terminal shows: it is measured under whatever load arrives, not against an open-loop schedule, so a stall that holds clients back is not counted in full.";

/** Kicker, headline and deck from what the gateway last said, honest about gaps. */
export function labLead(lab: LatencyLab | null, state: LabState, lastOkAt: number, clock: (ms: number) => string): LabLead {
  if (!lab) {
    if (state === "offline")
      return {
        kicker: "Latency report",
        headline: "The gateway is not answering",
        deck: "The lab polls the gateway's /latency once a second through this web server. It will fill in as soon as the gateway answers; nothing below is sample data.",
      };
    return { kicker: "Latency report", headline: "Asking the gateway for its histograms", deck: DECK };
  }
  const kicker = state === "offline" ? `Gateway offline, figures from ${clock(lastOkAt)}` : `Latency report, last ${lab.window_s} s`;
  const p50 = rank(lab.window, "p50");
  const p999 = rank(lab.window, "p99.9");
  if (lab.window.count > 0 && p50 && p999)
    return {
      kicker,
      headline: `Half the commands finish within ${us(p50.us)} µs; one in a thousand takes over ${us(p999.us)}`,
      deck: DECK,
    };
  if (lab.cumulative.count > 0)
    return {
      kicker,
      headline: `No commands in the last ${lab.window_s} seconds`,
      deck: `The window is idle, so its histogram is empty; ${fmt(lab.cumulative.count)} commands since the gateway started are in the table on the right. Start the bots or place an order on the Terminal to see it move.`,
    };
  return {
    kicker,
    headline: "No command has been matched yet",
    deck: "The gateway is up but has not processed a command since it started. Start the bots or place an order on the Terminal; the histogram fills from the next completed window.",
  };
}
