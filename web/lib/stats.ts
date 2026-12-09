// Polls the gateway's /stats (through the web server's proxy) once a second.

import type { LatencyStats, StatsResponse } from "./protocol";

export class StatsPoller {
  latest: StatsResponse | null = null;
  ok = false;
  /** Highest orders/s seen, for the gauge's scale. */
  peakOps = 0;
  version = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private stopped = true;
  private ctrl: AbortController | null = null;
  /** Bumped by every start and stop, so a request from an older run cannot reschedule. */
  private gen = 0;

  constructor(
    private readonly url = "/api/gateway/stats",
    private readonly intervalMs = 1000,
  ) {}

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    void this.tick(++this.gen);
  }

  stop(): void {
    this.stopped = true;
    this.gen++;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    this.ctrl?.abort();
  }

  private async tick(gen: number): Promise<void> {
    const ctrl = new AbortController();
    this.ctrl = ctrl;
    try {
      const res = await fetch(this.url, { cache: "no-store", signal: ctrl.signal });
      if (!res.ok) throw new Error(String(res.status));
      const s = (await res.json()) as StatsResponse;
      if (gen !== this.gen) return;
      this.latest = s;
      this.ok = true;
      this.peakOps = Math.max(this.peakOps, s.orders_per_sec);
    } catch {
      if (gen !== this.gen) return;
      this.ok = false;
    }
    this.version++;
    this.timer = setTimeout(() => void this.tick(gen), this.intervalMs);
  }
}

export interface LiveLatency {
  l: LatencyStats;
  /** True when the figures cover only the gateway's last rolling window. */
  windowed: boolean;
  /** "last 10 s" or "since start". */
  span: string;
}

/**
 * The latency the terminal shows live: the last completed rolling window, so the figures
 * follow the current load, falling back to the all-time histogram when that window was
 * idle or the gateway does not report one. Null before any command completed.
 */
export function liveLatency(s: StatsResponse | null | undefined): LiveLatency | null {
  if (!s) return null;
  const w = s.latency_window;
  if (w && w.count > 0) return { l: w, windowed: true, span: `last ${s.latency_window_s ?? 10} s` };
  if (s.latency && s.latency.count > 0) return { l: s.latency, windowed: false, span: "since start" };
  return null;
}

/** Gauge scale: the smallest 1, 2.5 or 5 x 10^k that holds the peak with headroom. */
export function gaugeScale(peak: number): number {
  const need = Math.max(100, peak * 1.1);
  const mag = Math.pow(10, Math.floor(Math.log10(need)));
  for (const m of [1, 2.5, 5, 10]) if (m * mag >= need) return m * mag;
  return 10 * mag;
}

export function compact(n: number): string {
  if (n >= 1e6) return `${+(n / 1e6).toFixed(1)}M`;
  if (n >= 1e3) return `${+(n / 1e3).toFixed(1)}k`;
  return String(Math.round(n));
}

export interface HistBar {
  /** Height 0..1 (log count, normalised). */
  h: number;
  v0: number;
  v1: number;
}

/**
 * Latency distribution shape interpolated from the gateway's percentiles: the CDF is
 * taken as piecewise linear in log(µs) through (p50/2, 0), (p50, .5), (p99, .99),
 * (p99.9, .999), (max, 1). It is a picture of the four figures, not raw buckets.
 */
export function latencyShape(l: { count: number; p50_us: number; p99_us: number; p999_us: number; max_us: number }, lo: number, hi: number, bars = 24): HistBar[] {
  const pts: Array<[number, number]> = [
    [Math.log(Math.max(1e-3, l.p50_us / 2)), 0],
    [Math.log(Math.max(1e-3, l.p50_us)), 0.5],
    [Math.log(Math.max(1e-3, l.p99_us)), 0.99],
    [Math.log(Math.max(1e-3, l.p999_us)), 0.999],
    [Math.log(Math.max(1e-3, l.max_us)), 1],
  ];
  const cdf = (v: number) => {
    const x = Math.log(v);
    if (x <= pts[0][0]) return 0;
    for (let i = 1; i < pts.length; i++) {
      if (x <= pts[i][0]) {
        const [x0, y0] = pts[i - 1];
        const [x1, y1] = pts[i];
        return x1 > x0 ? y0 + ((y1 - y0) * (x - x0)) / (x1 - x0) : y1;
      }
    }
    return 1;
  };
  const r = Math.pow(hi / lo, 1 / bars);
  const out: HistBar[] = [];
  let max = 0;
  for (let i = 0; i < bars; i++) {
    const v0 = lo * Math.pow(r, i);
    const v1 = v0 * r;
    const c = Math.max(0, cdf(v1) - cdf(v0)) * l.count;
    const h = Math.log10(c + 1);
    max = Math.max(max, h);
    out.push({ h, v0, v1 });
  }
  for (const b of out) b.h = max > 0 ? b.h / max : 0;
  return out;
}

/** Log2 axis covering the percentiles: whole octaves, at least six. */
export function latencyAxis(p50: number, max: number): { lo: number; hi: number } {
  let lo = Math.pow(2, Math.floor(Math.log2(Math.max(0.25, p50 / 2))));
  let hi = Math.pow(2, Math.ceil(Math.log2(Math.max(lo * 2, max))));
  while (Math.log2(hi / lo) < 6) hi *= 2;
  if (!Number.isFinite(lo) || !Number.isFinite(hi)) {
    lo = 1;
    hi = 64;
  }
  return { lo, hi };
}
