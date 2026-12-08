import { fmt, us } from "@/lib/format";
import { heat, rgb } from "@/lib/heat";
import { compact, gaugeScale, latencyAxis, latencyShape, liveLatency, type StatsPoller } from "@/lib/stats";

const GAUGE_TICKS = Array.from({ length: 11 }, (_, i) => i);

/** Orders a second from /stats, on a gauge whose scale follows the session peak. */
export function ThroughputPanel({ stats, tradesLastSecond }: { stats: StatsPoller; tradesLastSecond: number }) {
  const ops = stats.latest?.orders_per_sec ?? null;
  const scale = gaugeScale(stats.peakOps);
  const needle = ops === null ? 0 : Math.min(1, ops / scale) * 100;
  return (
    <div style={{ minWidth: 0 }}>
      <h2 className="tf-h">Orders a second</h2>
      <div className="tf-big" data-testid="ops">
        {ops === null ? "—" : fmt(ops)}
      </div>
      <div className="tf-gauge" role="img" aria-label={`Gauge from 0 to ${fmt(scale)} orders per second`}>
        <div className="tf-gauge-axis" />
        <div className="tf-gauge-zone" />
        {GAUGE_TICKS.map((i) => (
          <div
            key={i}
            className="tf-gauge-tick"
            style={{ left: `${i * 10}%`, top: i % 2 === 0 ? 7 : 9, height: i % 2 === 0 ? 6 : 4 }}
          />
        ))}
        <span className="tf-gauge-label" style={{ left: 0, transform: "none" }}>
          0
        </span>
        <span className="tf-gauge-label" style={{ left: "40%" }}>
          {compact(scale * 0.4)}
        </span>
        <span className="tf-gauge-label" style={{ left: "80%" }}>
          {compact(scale * 0.8)}
        </span>
        <div className="tf-gauge-needle" style={{ left: `${needle.toFixed(2)}%` }} />
      </div>
      <div className="tf-ash">{fmt(tradesLastSecond)} trades in the last second</div>
    </div>
  );
}

/** Match latency percentiles from /stats and a log2 picture of them. */
export function LatencyPanel({ stats }: { stats: StatsPoller }) {
  const live = liveLatency(stats.latest);
  const l = live?.l;
  const has = !!l;
  const { lo, hi } = has ? latencyAxis(l.p50_us, l.max_us) : { lo: 1, hi: 64 };
  const bars = has ? latencyShape(l, lo, hi, 24) : [];
  const octaves = Math.round(Math.log2(hi / lo));
  const every = octaves > 6 ? 2 : 1;
  const ticks: number[] = [];
  for (let i = 0; i <= octaves; i += every) ticks.push(lo * Math.pow(2, i));
  const lx = (v: number) => (Math.log(v / lo) / Math.log(hi / lo)) * 100;
  // Pin labels stagger onto a second row when they would collide.
  const pins: Array<{ name: string; x: number; row: number }> = [];
  if (has) {
    for (const [name, v] of [
      ["p50", l.p50_us],
      ["p99", l.p99_us],
      ["max", l.max_us],
    ] as const) {
      const x = Math.min(100, Math.max(0, lx(v)));
      const prev = pins[pins.length - 1];
      pins.push({ name, x, row: prev && x - prev.x < 24 && prev.row === 0 ? 1 : 0 });
    }
  }

  return (
    <div className="tf-rule tf-lat">
      <div>
        <div style={{ display: "flex", alignItems: "baseline", gap: 8 }}>
          <h2 className="tf-h">Match latency</h2>
          <span className="tf-ash" data-testid="latency-span">
            µs{live ? `, ${live.span}` : ""}
          </span>
        </div>
        <div className="tf-lat-figs" data-testid="latency">
          <div>
            <div className="tf-ash">p50</div>
            <b>{has ? us(l.p50_us) : "—"}</b>
          </div>
          <div>
            <div className="tf-ash">p99</div>
            <b>{has ? us(l.p99_us) : "—"}</b>
          </div>
          <div>
            <div className="tf-ash">p99.9</div>
            <b>{has ? us(l.p999_us) : "—"}</b>
          </div>
          <div>
            <div className="tf-ash">max</div>
            <b>{has ? us(l.max_us) : "—"}</b>
          </div>
        </div>
      </div>
      <div className="tf-hist" role="img" aria-label={has ? `Latency shape from p50 ${us(l.p50_us)} to max ${us(l.max_us)} microseconds, log2 axis` : "No latency samples yet"}>
        <div className="tf-hist-bars">
          {bars.length
            ? bars.map((b, i) => (
                <span key={i} style={{ height: `${(b.h * 100).toFixed(1)}%`, background: rgb(heat(0.3 + (i / 23) * 0.7)) }} />
              ))
            : null}
        </div>
        {pins.map((p) => {
          const right = p.x > 80;
          return (
            <div key={p.name} className="tf-pin" style={{ left: `${p.x.toFixed(2)}%` }}>
              <span
                className="tf-bone"
                style={{ left: right ? -4 : 4, top: p.row ? 14 : -3, transform: right ? "translateX(-100%)" : "none" }}
              >
                {p.name}
              </span>
            </div>
          );
        })}
        {ticks.map((v, i) => (
          <span
            key={v}
            className="tf-hist-tick"
            style={{
              left: `${lx(v).toFixed(2)}%`,
              transform: i === 0 ? "translate(0, 3px)" : lx(v) > 97 ? "translate(-100%, 3px)" : undefined,
            }}
          >
            {v < 1 ? v.toFixed(v < 0.5 ? 2 : 1) : v >= 1000 ? `${+(v / 1024).toFixed(1)}k` : fmt(v)}
          </span>
        ))}
      </div>
    </div>
  );
}
