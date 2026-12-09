"use client";

import { fmt, us } from "@/lib/format";
import { heat, levelHeat, rgb } from "@/lib/heat";
import {
  DIAL_SEGMENTS,
  countPos,
  decadeLabel,
  decadeTop,
  histBars,
  histExtent,
  ladderSteps,
  litSegments,
  logPos,
  maxCount,
  octaveAxis,
  octaveLabel,
  octaveTicks,
  occupancyPct,
  outlineRuns,
  rank,
  seriesAxis,
  seriesRuns,
  seriesSpan,
  stepText,
  type SeriesKey,
} from "@/lib/latency";
import type { LatencyHistogram, LatencyLab, LatencyRank, RingOccupancy } from "@/lib/protocol";
import { useWidth } from "./useWidth";

/** Approximate advance of the mono face at the charts' 12px (Martian Mono, 87.5% width). */
const CH = 7.9;
const textWidth = (s: string) => s.length * CH;

// ---- Histogram with the percentile ladder hung from its axis ----------------------------

const HM = { l: 40, r: 10, t: 10 };
const H_PLOT = 200;
const AXIS_H = 24;
const ROW = 20;

export function Histogram({ lab, previous, empty }: { lab: LatencyLab | null; previous: LatencyHistogram | null; empty: string }) {
  const [ref, W] = useWidth<HTMLDivElement>();
  const win = lab && lab.window.count > 0 ? lab.window : null;
  const prev = previous && previous.count > 0 ? previous : null;
  const ax = octaveAxis([...histExtent(win), ...histExtent(prev), ...histExtent(lab?.cumulative)], 6);
  const top = decadeTop(maxCount(win, prev));
  const plotW = Math.max(1, W - HM.l - HM.r);
  const X = (p: number) => HM.l + p * plotW;
  const yb = HM.t + H_PLOT;
  const Y = (h: number) => yb - h * H_PLOT;
  const ladder = win?.ladder ?? [];
  const steps = ladderSteps(ladder, ax, (r) => (textWidth(stepText(r).join("  ")) + 14) / plotW);
  const rowsTop = yb + AXIS_H + 6;
  const H = rowsTop + Math.max(ladder.length, 1) * ROW + 4;
  const ticks = octaveTicks(ax, Math.max(3, Math.floor(plotW / 52)));
  const decades = Array.from({ length: top + 1 }, (_, i) => i);
  const label = win
    ? `Histogram of ${fmt(win.count)} commands in the last ${lab?.window_s ?? 10} s on a log2 axis from ${octaveLabel(ax.lo)} to ${octaveLabel(ax.hi)} µs, ${ladder
        .map((r) => `${r.label} ${us(r.us)} µs with ${fmt(r.slower)} slower`)
        .join(", ")}${prev ? "; the previous window is drawn as a dashed outline" : ""}.`
    : empty;

  return (
    <div ref={ref} className="lb-chart" data-testid="histogram" data-count={win?.count ?? 0}>
      {W > 0 ? (
        <svg className="lb-svg" width={W} height={H} role="img" aria-label={label}>
          {decades.map((e) => {
            const y = Y(countPos(Math.pow(10, e), top));
            return (
              <g key={e}>
                <line x1={HM.l} x2={W - HM.r} y1={y} y2={y} className="lb-gridline" />
                <text x={HM.l - 8} y={y} textAnchor="end" dominantBaseline="middle">
                  {decadeLabel(e)}
                </text>
              </g>
            );
          })}
          {win
            ? histBars(win.buckets, ax, top).map((b) => (
                <rect
                  key={b.b.index}
                  x={X(b.x0) + 0.5}
                  y={Y(b.h)}
                  width={Math.max(1, X(b.x1) - X(b.x0) - 1)}
                  height={Math.max(0, yb - Y(b.h))}
                  fill={rgb(heat(0.3 + 0.7 * ((b.x0 + b.x1) / 2)))}
                />
              ))
            : null}
          {prev
            ? outlineRuns(prev.buckets, ax, top).map((run, i) => (
                <path key={i} className="lb-prev" d={run.map(([x, y], j) => `${j ? "L" : "M"}${X(x).toFixed(1)},${Y(y).toFixed(1)}`).join("")} />
              ))
            : null}
          <line x1={HM.l} x2={W - HM.r} y1={yb} y2={yb} className="lb-axis" />
          {ticks.map((v, i) => {
            const x = X(logPos(v, ax));
            const anchor = i === 0 ? "start" : x > W - HM.r - 20 ? "end" : "middle";
            return (
              <g key={v}>
                <line x1={x} x2={x} y1={yb} y2={yb + 4} className="lb-axis" />
                <text x={x} y={yb + 17} textAnchor={anchor}>
                  {octaveLabel(v)}
                </text>
              </g>
            );
          })}
          {!win ? (
            <text x={HM.l + plotW / 2} y={HM.t + H_PLOT / 2} textAnchor="middle" className="lb-empty">
              {empty}
            </text>
          ) : null}
          {steps.map((s, i) => {
            const x = X(s.x);
            const y = rowsTop + i * ROW + ROW / 2;
            const [name, val, slow] = stepText(s.rank);
            return (
              <g key={s.rank.label}>
                <line x1={x} x2={x} y1={yb + 1} y2={y} className="lb-drop" />
                <rect x={x - 3} y={y - 3} width={6} height={6} className="lb-step" />
                <text x={s.flip ? x - 9 : x + 9} y={y} dominantBaseline="middle" textAnchor={s.flip ? "end" : "start"} className="lb-halo">
                  <tspan className="lb-t-bone">{name}</tspan>
                  <tspan className="lb-t-steel">{`  ${val}`}</tspan>
                  <tspan>{`  ${slow}`}</tspan>
                </text>
              </g>
            );
          })}
        </svg>
      ) : (
        <div style={{ height: 380 }} />
      )}
    </div>
  );
}

// ---- Latency over time ----------------------------------------------------------------

const SM = { l: 40, r: 58, t: 10 };
const S_PLOT = 170;
const STRIP = 7;

const LINES: ReadonlyArray<{ key: SeriesKey; label: string; cls: string }> = [
  { key: "p999_us", label: "p99.9", cls: "lb-l999" },
  { key: "p99_us", label: "p99", cls: "lb-l99" },
  { key: "p50_us", label: "p50", cls: "lb-l50" },
];

export function SeriesChart({ lab, empty }: { lab: LatencyLab | null; empty: string }) {
  const [ref, W] = useWidth<HTMLDivElement>();
  const series = lab?.series ?? [];
  const span = seriesSpan(series, 120);
  const busy = series.filter((p) => p.count > 0);
  const ax = seriesAxis(series);
  const plotW = Math.max(1, W - SM.l - SM.r);
  const yb = SM.t + S_PLOT;
  const stripY = yb + 6;
  const H = stripY + STRIP + 22;
  const X = (t: number) => (span ? SM.l + ((t - span.t0) / (span.t1 - span.t0)) * plotW : SM.l);
  const Y = (v: number) => yb - logPos(v, ax) * S_PLOT;
  const yTicks = octaveTicks(ax, Math.max(3, Math.floor(S_PLOT / 30)));
  const peak = Math.max(1, ...series.map((p) => p.count));

  // Direct labels at the right end of each line, pushed apart so they never overlap.
  const last = busy[busy.length - 1];
  const ends = last
    ? LINES.map((l) => ({ ...l, y: Y(last[l.key]) }))
        .sort((a, b) => a.y - b.y)
        .reduce<Array<{ key: SeriesKey; label: string; cls: string; y: number }>>((acc, e) => {
          const prev = acc[acc.length - 1];
          acc.push({ ...e, y: prev ? Math.max(e.y, prev.y + 13) : e.y });
          return acc;
        }, [])
    : [];

  const p99s = busy.map((p) => p.p99_us);
  const label = busy.length
    ? `p50, p99 and p99.9 for each of the last ${series.length} seconds on a log2 µs axis; ${busy.length} seconds had commands, p99 ranged from ${us(Math.min(...p99s))} to ${us(Math.max(...p99s))} µs.`
    : empty;

  return (
    <div ref={ref} className="lb-chart" data-testid="series" data-points={series.length}>
      {W > 0 ? (
        <svg className="lb-svg" width={W} height={H} role="img" aria-label={label}>
          {yTicks.map((v) => (
            <g key={v}>
              <line x1={SM.l} x2={W - SM.r} y1={Y(v)} y2={Y(v)} className="lb-gridline" />
              <text x={SM.l - 8} y={Y(v)} textAnchor="end" dominantBaseline="middle">
                {octaveLabel(v)}
              </text>
            </g>
          ))}
          <line x1={SM.l} x2={W - SM.r} y1={yb} y2={yb} className="lb-axis" />
          {span
            ? series.map((p) => (
                <rect
                  key={p.t_ms}
                  x={X(p.t_ms - 1000) + 0.5}
                  y={stripY}
                  width={Math.max(1, X(p.t_ms) - X(p.t_ms - 1000) - 1)}
                  height={STRIP}
                  fill={p.count > 0 ? rgb(heat(0.2 + 0.8 * levelHeat(p.count, peak))) : "#2e2a26"}
                />
              ))
            : null}
          {(plotW < 320 ? [120, 60, 0] : [120, 90, 60, 30, 0]).map((s) => {
            const x = SM.l + ((120 - s) / 120) * plotW;
            return (
              <text key={s} x={x} y={stripY + STRIP + 15} textAnchor={s === 120 ? "start" : s === 0 ? "end" : "middle"}>
                {s === 0 ? "now" : `−${s} s`}
              </text>
            );
          })}
          {span
            ? LINES.map((l) =>
                seriesRuns(series, l.key).map((run, i) =>
                  run.length > 1 ? (
                    <path key={`${l.key}${i}`} className={l.cls} d={run.map((p, j) => `${j ? "L" : "M"}${X(p.t).toFixed(1)},${Y(p.v).toFixed(1)}`).join("")} />
                  ) : (
                    <circle key={`${l.key}${i}`} className={`${l.cls} lb-lone`} cx={X(run[0].t)} cy={Y(run[0].v)} r={1.8} />
                  ),
                ),
              )
            : null}
          {ends.map((e) => (
            <text key={e.key} x={W - SM.r + 8} y={e.y} dominantBaseline="middle" className={e.key === "p99_us" ? "lb-t-steel" : e.key === "p999_us" ? "lb-t-bone" : undefined}>
              {e.label}
            </text>
          ))}
          {!busy.length ? (
            <text x={SM.l + plotW / 2} y={SM.t + S_PLOT / 2} textAnchor="middle" className="lb-empty">
              {empty}
            </text>
          ) : null}
        </svg>
      ) : (
        <div style={{ height: 230 }} />
      )}
    </div>
  );
}

// ---- Ring dial ------------------------------------------------------------------------

const D = 150;
const C = D / 2;
const R0 = 50;
const R1 = 64;

function sector(i: number, n: number, r0: number, r1: number, gapDeg: number): string {
  const a0 = ((i / n) * 360 + gapDeg / 2 - 90) * (Math.PI / 180);
  const a1 = (((i + 1) / n) * 360 - gapDeg / 2 - 90) * (Math.PI / 180);
  const p = (r: number, a: number) => `${(C + r * Math.cos(a)).toFixed(2)},${(C + r * Math.sin(a)).toFixed(2)}`;
  return `M${p(r1, a0)}A${r1},${r1} 0 0 1 ${p(r1, a1)}L${p(r0, a1)}A${r0},${r0} 0 0 0 ${p(r0, a0)}Z`;
}

export function RingDial({ name, what, ring }: { name: string; what: string; ring: RingOccupancy | null }) {
  const lit = ring ? litSegments(ring.peak_1s, ring.capacity) : 0;
  const hw = ring ? litSegments(ring.high_water, ring.capacity) : 0;
  const hwAngle = ((hw / DIAL_SEGMENTS) * 360 - 90) * (Math.PI / 180);
  const label = ring
    ? `${name}: peak ${fmt(ring.peak_1s)} of ${fmt(ring.capacity)} slots over the last second (${occupancyPct(ring.peak_1s, ring.capacity)}), high water ${fmt(ring.high_water)} since start (${occupancyPct(ring.high_water, ring.capacity)}).`
    : `${name}: no reading.`;
  return (
    <figure className="lb-dial" data-testid={`ring-${name.toLowerCase()}`}>
      <svg width={D} height={D} viewBox={`0 0 ${D} ${D}`} role="img" aria-label={label} className="lb-svg">
        {Array.from({ length: DIAL_SEGMENTS }, (_, i) => (
          <path
            key={i}
            d={sector(i, DIAL_SEGMENTS, R0, R1, 1.6)}
            fill={i < lit ? rgb(heat(0.4 + 0.6 * (i / (DIAL_SEGMENTS - 1)))) : "#2e2a26"}
          />
        ))}
        {ring && ring.high_water > 0 ? (
          <line
            x1={C + (R1 + 3) * Math.cos(hwAngle)}
            y1={C + (R1 + 3) * Math.sin(hwAngle)}
            x2={C + (R1 + 10) * Math.cos(hwAngle)}
            y2={C + (R1 + 10) * Math.sin(hwAngle)}
            className="lb-hw"
          />
        ) : null}
        <text x={C} y={C - 2} textAnchor="middle" className="lb-dial-n">
          {ring ? fmt(ring.peak_1s) : "—"}
        </text>
        <text x={C} y={C + 16} textAnchor="middle">
          {ring ? occupancyPct(ring.peak_1s, ring.capacity) : ""}
        </text>
      </svg>
      <figcaption>
        <span className="tf-d en-sub">{name}</span>
        <span className="tf-ash">{what}</span>
        <span className="tf-ash">
          {ring ? (
            <>
              <span className="tf-steel">{fmt(ring.capacity)}</span> slots
            </>
          ) : (
            "—"
          )}
        </span>
        <span className="tf-ash">
          High water{" "}
          {ring ? (
            <>
              <span className="tf-steel">{fmt(ring.high_water)}</span> · {occupancyPct(ring.high_water, ring.capacity)}
            </>
          ) : (
            "—"
          )}
        </span>
      </figcaption>
    </figure>
  );
}

// ---- Ladder table -----------------------------------------------------------------------

export function LadderTable({ lab }: { lab: LatencyLab | null }) {
  const labels = ["p50", "p90", "p99", "p99.9", "p99.99", "max"];
  const w = lab?.window;
  const c = lab?.cumulative;
  const cell = (r: LatencyRank | undefined) => (r ? us(r.us) : "—");
  const slow = (r: LatencyRank | undefined) => (r ? (r.label === "max" ? "" : fmt(r.slower)) : "");
  return (
    <div className="en-scroll">
      <table className="en-runs lb-ladder" data-testid="ladder">
        <colgroup>
          <col style={{ width: 62 }} />
          <col />
          <col />
          <col />
          <col />
        </colgroup>
        <thead>
          <tr>
            <th scope="col">Rank</th>
            <th scope="col" className="en-num">
              Last {lab?.window_s ?? 10} s
            </th>
            <th scope="col" className="en-num">
              Slower
            </th>
            <th scope="col" className="en-num">
              Since start
            </th>
            <th scope="col" className="en-num">
              Slower
            </th>
          </tr>
        </thead>
        <tbody>
          {labels.map((l) => (
            <tr key={l}>
              <th scope="row" className="tf-bone">
                {l}
              </th>
              <td className="en-num">{cell(rank(w, l))}</td>
              <td className="en-num tf-ash">{slow(rank(w, l))}</td>
              <td className="en-num">{cell(rank(c, l))}</td>
              <td className="en-num tf-ash">{slow(rank(c, l))}</td>
            </tr>
          ))}
        </tbody>
        <tbody className="lb-ladder-foot">
          <tr>
            <th scope="row" className="tf-ash">
              Count
            </th>
            <td className="en-num" colSpan={2}>
              {w ? fmt(w.count) : "—"}
            </td>
            <td className="en-num" colSpan={2}>
              {c ? fmt(c.count) : "—"}
            </td>
          </tr>
          <tr>
            <th scope="row" className="tf-ash">
              Min
            </th>
            <td className="en-num" colSpan={2}>
              {w && w.count ? us(w.min_us) : "—"}
            </td>
            <td className="en-num" colSpan={2}>
              {c && c.count ? us(c.min_us) : "—"}
            </td>
          </tr>
          <tr>
            <th scope="row" className="tf-ash">
              Mean
            </th>
            <td className="en-num" colSpan={2}>
              {w && w.count ? us(w.mean_us) : "—"}
            </td>
            <td className="en-num" colSpan={2}>
              {c && c.count ? us(c.mean_us) : "—"}
            </td>
          </tr>
        </tbody>
      </table>
    </div>
  );
}
