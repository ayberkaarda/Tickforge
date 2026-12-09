import { afterEach, describe, expect, it, vi } from "vitest";
import {
  LabPoller,
  countPos,
  decadeLabel,
  decadeTop,
  histBars,
  labLead,
  ladderSteps,
  litSegments,
  logPos,
  maxCount,
  occupancyPct,
  octaveAxis,
  octaveLabel,
  octaveTicks,
  outlineRuns,
  seriesAxis,
  seriesRuns,
  seriesSpan,
  slowerText,
  stepText,
} from "./latency";
import type { LatencyBucket, LatencyHistogram, LatencyLab, LatencyPoint, LatencyRank } from "./protocol";

// Buckets exactly as the gateway defines them: index i spans 2^(i/5) to 2^((i+1)/5) ns.
const bucket = (index: number, count: number): LatencyBucket => ({
  index,
  lo_us: Math.pow(2, index / 5) / 1000,
  hi_us: Math.pow(2, (index + 1) / 5) / 1000,
  count,
});

const ladder = (pairs: Array<[string, number, number]>): LatencyRank[] =>
  pairs.map(([label, us, slower]) => ({ label, quantile: label === "max" ? 1 : 0.5, us, slower }));

const hist = (buckets: LatencyBucket[], extra: Partial<LatencyHistogram> = {}): LatencyHistogram => ({
  count: buckets.reduce((s, b) => s + b.count, 0),
  min_us: buckets[0]?.lo_us ?? 0,
  mean_us: 10,
  buckets,
  ladder: [],
  ...extra,
});

const empty: LatencyHistogram = { count: 0, min_us: 0, mean_us: 0, buckets: [], ladder: [] };

const lab = (over: Partial<LatencyLab> = {}): LatencyLab => ({
  buckets_per_octave: 5,
  window_s: 10,
  window: empty,
  cumulative: empty,
  series: [],
  rings: { inbound: { capacity: 65536, peak_1s: 0, high_water: 0 }, outbound: { capacity: 262144, peak_1s: 0, high_water: 0 } },
  orders_per_sec: 0,
  ...over,
});

describe("log2 µs axis", () => {
  it("covers the values with whole octaves, at least the minimum wide", () => {
    expect(octaveAxis([3, 40])).toEqual({ lo: 2, hi: 128 });
    const a = octaveAxis([5, 6], 6);
    expect(Math.log2(a.hi / a.lo)).toBe(6);
    expect(a.lo).toBeLessThanOrEqual(5);
    expect(a.hi).toBeGreaterThanOrEqual(6);
    expect(octaveAxis([0.3, 4000], 6)).toEqual({ lo: 0.25, hi: 4096 });
  });

  it("ignores zero, negative and non-finite values and has a default", () => {
    expect(octaveAxis([0, -1, NaN, Infinity])).toEqual({ lo: 1, hi: 64 });
    expect(octaveAxis([], 4)).toEqual({ lo: 1, hi: 16 });
  });

  it("puts a gateway bucket five to an octave", () => {
    const ax = { lo: 1, hi: 1024 };
    // Bucket 50 starts at 1024 ns = 1.024 µs; five buckets later is one octave up.
    const b = histBars([bucket(50, 1), bucket(55, 1)], ax, 1);
    expect(b[1].x0 - b[0].x0).toBeCloseTo(1 / 10, 9);
    expect(b[0].x1 - b[0].x0).toBeCloseTo(1 / 50, 9);
    expect(logPos(32, ax)).toBeCloseTo(0.5, 9);
    expect(logPos(0.5, ax)).toBe(0);
    expect(logPos(4096, ax)).toBe(1);
    expect(logPos(0, ax)).toBe(0);
  });

  it("thins octave ticks to fit and labels them like the terminal", () => {
    expect(octaveTicks({ lo: 1, hi: 64 }, 10)).toEqual([1, 2, 4, 8, 16, 32, 64]);
    expect(octaveTicks({ lo: 1, hi: 4096 }, 7)).toEqual([1, 4, 16, 64, 256, 1024, 4096]);
    expect([0.25, 0.5, 1, 512, 1024, 16384, 2 ** 21].map(octaveLabel)).toEqual(["0.25", "0.5", "1", "512", "1k", "16k", "2M"]);
  });
});

describe("log10 count axis", () => {
  it("tops out at the decade holding the largest count", () => {
    expect(decadeTop(0)).toBe(1);
    expect(decadeTop(10)).toBe(1);
    expect(decadeTop(11)).toBe(2);
    expect(decadeTop(1000)).toBe(3);
    expect(decadeTop(54_321)).toBe(5);
    expect([0, 1, 3, 4, 6].map(decadeLabel)).toEqual(["1", "10", "1k", "10k", "1M"]);
  });

  it("shows a single sample and fills at the top decade", () => {
    expect(countPos(0, 3)).toBe(0);
    expect(countPos(1, 3)).toBeGreaterThan(0.05);
    expect(countPos(1000, 3)).toBeCloseTo(1, 9);
    expect(countPos(10, 3)).toBeLessThan(countPos(100, 3));
    expect(countPos(1e9, 3)).toBe(1);
  });

  it("takes the largest bucket across histograms", () => {
    expect(maxCount(hist([bucket(1, 5), bucket(2, 9)]), null, hist([bucket(3, 7)]))).toBe(9);
    expect(maxCount()).toBe(0);
  });
});

describe("previous-window outline", () => {
  it("draws one closed run per group of adjacent buckets", () => {
    const ax = { lo: 1, hi: 1024 };
    const runs = outlineRuns([bucket(50, 10), bucket(51, 100), bucket(60, 1)], ax, 2);
    expect(runs).toHaveLength(2);
    const [a, b] = runs;
    // Up, across each bucket, down: 2 + 2 per bucket.
    expect(a).toHaveLength(2 + 2 * 2);
    expect(a[0][1]).toBe(0);
    expect(a[a.length - 1][1]).toBe(0);
    expect(a[0][0]).toBeCloseTo(logPos(bucket(50, 0).lo_us, ax), 9);
    expect(a[a.length - 1][0]).toBeCloseTo(logPos(bucket(51, 0).hi_us, ax), 9);
    expect(a[3][1]).toBeCloseTo(countPos(100, 2), 9);
    expect(b).toHaveLength(4);
    expect(outlineRuns([], ax, 2)).toEqual([]);
  });
});

describe("percentile ladder", () => {
  const ranks = ladder([
    ["p50", 2, 500],
    ["p90", 8, 100],
    ["p99", 30, 10],
    ["p99.9", 200, 1],
    ["p99.99", 900, 0],
    ["max", 1000, 0],
  ]);

  it("hangs the slowest rank nearest the axis and flips labels that would run off", () => {
    const ax = { lo: 1, hi: 1024 };
    const steps = ladderSteps(ranks, ax, () => 0.25);
    expect(steps.map((s) => s.rank.label)).toEqual(["max", "p99.99", "p99.9", "p99", "p90", "p50"]);
    expect(steps.find((s) => s.rank.label === "p50")).toMatchObject({ x: 0.1, flip: false });
    expect(steps.find((s) => s.rank.label === "max")?.flip).toBe(true);
    // No room either side: the roomier side wins.
    expect(ladderSteps(ranks, ax, () => 0.95).find((s) => s.rank.label === "p50")?.flip).toBe(false);
  });

  it("says how many were slower", () => {
    expect(slowerText(0)).toBe("none slower");
    expect(slowerText(1)).toBe("1 slower");
    expect(slowerText(12_345)).toBe("12,345 slower");
    expect(stepText(ranks[2])).toEqual(["p99", "30.0 µs", "10 slower"]);
    expect(stepText(ranks[5])).toEqual(["max", "1,000 µs", "slowest"]);
  });
});

describe("per-second series", () => {
  const pt = (s: number, count: number, p99 = 20): LatencyPoint => ({ t_ms: 1_000_000 + s * 1000, count, p50_us: 5, p99_us: p99, p999_us: p99 * 2, max_us: p99 * 3 });

  it("breaks lines at idle seconds and at missing seconds", () => {
    const series = [pt(0, 5), pt(1, 5), pt(2, 0), pt(3, 5), pt(4, 5), pt(7, 5)];
    const runs = seriesRuns(series, "p99_us");
    expect(runs.map((r) => r.length)).toEqual([2, 2, 1]);
    expect(runs[1][0]).toEqual({ t: 1_003_000, v: 20 });
  });

  it("spans two minutes ending at the newest point", () => {
    expect(seriesSpan([])).toBeNull();
    expect(seriesSpan([pt(0, 1), pt(9, 1)])).toEqual({ t0: 1_009_000 - 120_000, t1: 1_009_000 });
  });

  it("scales to the busy seconds only", () => {
    const ax = seriesAxis([pt(0, 5, 20), pt(1, 0, 100_000)]);
    expect(ax.lo).toBeLessThanOrEqual(5);
    expect(ax.hi).toBeGreaterThanOrEqual(40);
    expect(ax.hi).toBeLessThan(1000);
  });
});

describe("ring dials", () => {
  it("lights one segment for any occupancy and all of them when full", () => {
    expect(litSegments(0, 65536)).toBe(0);
    expect(litSegments(1, 65536)).toBe(1);
    expect(litSegments(1024, 65536)).toBe(1);
    expect(litSegments(1025, 65536)).toBe(2);
    expect(litSegments(32768, 65536)).toBe(32);
    expect(litSegments(65536, 65536)).toBe(64);
    expect(litSegments(70000, 65536)).toBe(64);
    expect(litSegments(5, 0)).toBe(0);
  });

  it("prints occupancy as a share", () => {
    expect(occupancyPct(0, 65536)).toBe("0%");
    expect(occupancyPct(3, 65536)).toBe("<0.01%");
    expect(occupancyPct(1234, 65536)).toBe("1.88%");
    expect(occupancyPct(32768, 65536)).toBe("50%");
    expect(occupancyPct(65536, 65536)).toBe("100%");
  });
});

describe("lead", () => {
  const clock = () => "12:00:00.000";

  it("is honest before the first answer and when the gateway is down", () => {
    expect(labLead(null, "connecting", 0, clock).headline).toMatch(/Asking the gateway/);
    expect(labLead(null, "offline", 0, clock).headline).toBe("The gateway is not answering");
  });

  it("reads the window's ranks when it has commands", () => {
    const w = hist([bucket(70, 100)], { ladder: ladder([["p50", 46.3, 50], ["p99.9", 15_876, 0]]) });
    const l = labLead(lab({ window: w, cumulative: w }), "live", 0, clock);
    expect(l.kicker).toBe("Latency report, last 10 s");
    expect(l.headline).toBe("Half the commands finish within 46.3 µs; one in a thousand takes over 15,876");
  });

  it("says when the window is idle or nothing ran, and marks stale figures", () => {
    const c = hist([bucket(70, 100)]);
    expect(labLead(lab({ cumulative: c }), "live", 0, clock).headline).toBe("No commands in the last 10 seconds");
    expect(labLead(lab(), "live", 0, clock).headline).toBe("No command has been matched yet");
    expect(labLead(lab(), "offline", 0, clock).kicker).toBe("Gateway offline, figures from 12:00:00.000");
  });
});

describe("lab poller", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("compares no windows from a gateway that does not number them", () => {
    const p = new LabPoller();
    const a = hist([bucket(50, 3)]);
    const b = hist([bucket(52, 4)]);
    p.accept(lab({ window: a }));
    p.accept(lab({ window: b }));
    expect(p.previous).toBeNull();
    expect(p.state).toBe("live");
  });

  it("drops the previous window when the gateway restarted with the same window numbers", () => {
    const p = new LabPoller();
    const a = hist([bucket(50, 3)]);
    const b = hist([bucket(52, 4)]);
    p.accept(lab({ window: a, window_index: 4, started_ms: 1000 }));
    p.accept(lab({ window: b, window_index: 5, started_ms: 1000 }));
    expect(p.previous).toBe(a);
    // A new process that happens to be at window 5 too, then 6.
    p.accept(lab({ window: a, window_index: 5, started_ms: 9000 }));
    expect(p.previous).toBeNull();
    p.accept(lab({ window: b, window_index: 6, started_ms: 9000 }));
    expect(p.previous).toBe(a);
    // Window 4 of the old run followed by window 5 of a new one is no pair.
    const q = new LabPoller();
    q.accept(lab({ window: a, window_index: 4, started_ms: 1000 }));
    q.accept(lab({ window: b, window_index: 5, started_ms: 9000 }));
    expect(q.previous).toBeNull();
  });

  it("keeps the window just before the current one, by the gateway's window number", () => {
    const p = new LabPoller();
    const full = hist([bucket(50, 5)]);
    p.accept(lab({ window: full, window_index: 4, started_ms: 1 }));
    p.accept(lab({ window: full, window_index: 4, started_ms: 1 }));
    expect(p.previous).toBeNull();
    p.accept(lab({ window: { ...empty }, window_index: 5, started_ms: 1 }));
    expect(p.previous).toBe(full);
    // The next idle window looks the same as the last one but is a new window.
    const idle = { ...empty };
    p.accept(lab({ window: idle, window_index: 6, started_ms: 1 }));
    expect(p.previous?.count).toBe(0);
  });

  it("drops the previous window when windows were skipped or the gateway restarted", () => {
    const p = new LabPoller();
    const a = hist([bucket(50, 3)]);
    const b = hist([bucket(52, 4)]);
    p.accept(lab({ window: a, window_index: 4, started_ms: 1 }));
    p.accept(lab({ window: b, window_index: 5, started_ms: 1 }));
    expect(p.previous).toBe(a);
    // The tab slept through windows 6 to 8: window 9's predecessor was never seen.
    p.accept(lab({ window: a, window_index: 9, started_ms: 1 }));
    expect(p.previous).toBeNull();
    p.accept(lab({ window: b, window_index: 10, started_ms: 1 }));
    expect(p.previous).toBe(a);
    p.accept(lab({ window: a, window_index: 1, started_ms: 1 }));
    expect(p.previous).toBeNull();
  });

  it("goes offline on a failed request and reports through onChange", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("{}", { status: 502 })));
    const p = new LabPoller("/x", 60_000);
    expect(p.state).toBe("connecting");
    const changed = new Promise<void>((resolve) => p.onChange(resolve));
    p.start();
    await changed;
    p.stop();
    expect(p.state).toBe("offline");
    expect(p.latest).toBeNull();
  });

  it("ignores an answer that arrives after stop", async () => {
    let release: (r: Response) => void = () => {};
    vi.stubGlobal("fetch", vi.fn(() => new Promise<Response>((r) => (release = r))));
    const p = new LabPoller("/x", 60_000);
    p.start();
    p.stop();
    release(new Response(JSON.stringify(lab()), { status: 200 }));
    await new Promise((r) => setTimeout(r, 0));
    expect(p.latest).toBeNull();
    expect(p.version).toBe(0);
  });
});
