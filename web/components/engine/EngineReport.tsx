import { Fragment } from "react";
import { Glyph } from "@/components/Glyph";
import {
  BENCH,
  STATIONS,
  gain,
  loadtestScenarios,
  longIsoDate,
  micro,
  micros,
  millions,
  times,
  type LoadtestRow,
  type Station,
} from "@/lib/benchmarks";
import { heat, rgb } from "@/lib/heat";

type Bench = typeof BENCH;

const int = (n: number) => n.toLocaleString("en-US");

/** "closed (window 1024)" + "busy-spin" -> a reader's label for the scenario. */
export function scenarioLabel(mode: string, idle: string): { title: string; sub: string } {
  const closed = /^closed \(window (\d+)\)/.exec(mode);
  const open = /^open \(([\d.]+M\/s) target\)/.exec(mode);
  const title = closed
    ? `Closed loop, ${int(Number(closed[1]))} in flight`
    : open
      ? `Open loop, ${open[1]} offered`
      : mode;
  const sub = idle === "busy-spin" ? "idle: busy-spin" : /then park/.test(idle) ? "idle: spin, then park (default)" : `idle: ${idle}`;
  return { title, sub };
}

function Lead({ data }: { data: Bench }) {
  const replay = data.micro.find((m) => m.key === "replay")!;
  const closed = loadtestScenarios(data.loadtest).find((s) => s.mode.startsWith("closed"));
  const g = gain(replay.baseline, replay.dense);
  return (
    <section className="tf-top" aria-label="Lead">
      <div style={{ minWidth: 0 }}>
        <div className="tf-d tf-kicker">Engine report, measured {longIsoDate(data.measuredOn)}</div>
        <h1 className="tf-d tf-headline">
          Dense price levels and a slab push the book to {(replay.dense / 1e6).toFixed(1)} million commands a second
        </h1>
        <p className="tf-deck">
          The seeded replay stream through the book alone, one thread, criterion median: {times(g)} the BTreeMap
          baseline, which stays in the repository as the reference model for differential tests.
          {closed
            ? ` Through both rings on two threads the gain is ${times(gain(closed.baseline.ordersPerSec, closed.dense.ordersPerSec))},`
            : ""}{" "}
          and the same million commands give the same hash with either book.
        </p>
      </div>
      <div className="tf-last">
        <div className="tf-last-head">
          <span className="tf-d">Commands a second, book only</span>
          <span>seeded replay</span>
        </div>
        <div className="en-giant" data-testid="headline-figure">
          <span>{(replay.dense / 1e6).toFixed(1)}</span>
          <span className="en-giant-unit">M</span>
        </div>
        <div className="tf-last-meta">
          <span>
            Baseline <span className="tf-steel">{millions(replay.baseline)}</span>
          </span>
          <span>
            <span style={{ color: "var(--tf-straw)" }}>
              <Glyph kind="up" />
            </span>{" "}
            <span className="tf-steel">{times(g)}</span>
          </span>
          {closed ? (
            <span>
              Two threads{" "}
              <span className="tf-steel">
                {millions(closed.baseline.ordersPerSec)} → {millions(closed.dense.ordersPerSec)}
              </span>
            </span>
          ) : null}
        </div>
      </div>
    </section>
  );
}

function StationBox({ s }: { s: Station }) {
  return (
    <div className={`en-st${s.engine ? " is-engine" : ""}`}>
      <span className="tf-d en-st-name">{s.name}</span>
      <span className="tf-bone" style={{ marginTop: 4 }}>
        {s.role}
      </span>
      {s.facts.map((f) => (
        <span key={f} className="tf-ash">
          {f}
        </span>
      ))}
    </div>
  );
}

function Architecture({ data }: { data: Bench }) {
  const ring = loadtestScenarios(data.loadtest).find((s) => /then park/.test(s.idle));
  return (
    <section aria-label="Architecture">
      <div className="en-head">
        <h2 className="tf-h">The path of an order</h2>
        <span className="tf-ash">Two threads meet only at the rings; the engine thread is the only writer of the book.</span>
      </div>
      <div className="en-arch en-zones" aria-hidden="true">
        <div className="tf-d en-zone is-gw">Gateway, tokio</div>
        <div />
        <div className="tf-d en-zone">SPSC hand-off</div>
        <div />
        <div className="tf-d en-zone is-engine" style={{ gridColumn: "5 / 8" }}>
          Engine thread, no allocation after warm-up
        </div>
        <div />
        <div className="tf-d en-zone">SPSC hand-off</div>
        <div />
        <div className="tf-d en-zone is-gw">Gateway bridge</div>
      </div>
      <ol className="en-arch en-stations">
        {STATIONS.map((s, i) => (
          <Fragment key={s.name}>
            {i > 0 ? (
              <li className={`en-conn${i === 3 ? " en-c3" : ""}`} aria-hidden="true">
                <span />
              </li>
            ) : null}
            <li style={{ display: "flex", minWidth: 0 }}>
              <StationBox s={s} />
            </li>
          </Fragment>
        ))}
      </ol>
      {ring ? (
        <div className="en-through">
          <span className="tf-d en-sub">Through both rings</span>
          <span className="tf-ash">
            dense book, open loop at <span className="tf-steel">{millions(ring.dense.ordersPerSec)}</span> commands a second,
            send to first event read: p50 <span className="tf-steel">{micros(ring.dense.p50)} µs</span>, p99{" "}
            <span className="tf-steel">{micros(ring.dense.p99)} µs</span>, p99.9{" "}
            <span className="tf-steel">{micros(ring.dense.p999)} µs</span>. Per-hop medians are not measured yet.
          </span>
        </div>
      ) : null}
    </section>
  );
}

function Bar({ row, scale }: { row: LoadtestRow; scale: number }) {
  const f = row.ordersPerSec / scale;
  const dense = row.book === "dense";
  return (
    <div className="en-bar">
      <span
        className={dense ? "en-bar-fill" : "en-bar-ghost"}
        style={{ width: `${Math.max(0.5, f * 100).toFixed(1)}%`, background: dense ? rgb(heat(0.45 + 0.5 * Math.pow(f, 0.8))) : undefined }}
      />
      <span className={dense ? undefined : "tf-ash"}>{millions(row.ordersPerSec)}</span>
    </div>
  );
}

function Benchmarks({ data }: { data: Bench }) {
  const scenarios = loadtestScenarios(data.loadtest);
  const scale = Math.max(...data.loadtest.map((r) => r.ordersPerSec)) * 1.05;
  const h = data.harness;
  return (
    <div style={{ minWidth: 0 }}>
      <div className="en-head" style={{ marginBottom: 8 }}>
        <h2 className="tf-h">Load harness, two threads</h2>
        <span className="tf-ash">{int(h.commands / 1e6)}M seeded commands through both rings; latency is µs per command</span>
        <span className="en-legend tf-ash">
          <span>
            <i className="en-bar-ghost" />
            BTreeMap baseline
          </span>
          <span>
            <i style={{ background: "var(--tf-heat-4)" }} />
            Dense + slab
          </span>
        </span>
      </div>
      <div className="en-scroll">
        <table className="en-table" data-testid="loadtest">
          <colgroup>
            <col />
            <col style={{ width: 118 }} />
            <col style={{ width: "26%" }} />
            <col style={{ width: 56 }} />
            <col style={{ width: 60 }} />
            <col style={{ width: 60 }} />
            <col style={{ width: 60 }} />
            <col style={{ width: 52 }} />
          </colgroup>
          <thead>
            <tr>
              <th scope="col">Scenario</th>
              <th scope="col">Book</th>
              <th scope="col">Orders a second</th>
              <th scope="col" className="en-num">p50</th>
              <th scope="col" className="en-num">p99</th>
              <th scope="col" className="en-num">p99.9</th>
              <th scope="col" className="en-num">Max</th>
              <th scope="col" className="en-num">Gain</th>
            </tr>
          </thead>
          {scenarios.map((s) => {
            const label = scenarioLabel(s.mode, s.idle);
            const closed = s.mode.startsWith("closed");
            return (
              <tbody key={`${s.mode}/${s.idle}`}>
                {[s.baseline, s.dense].map((r) => {
                  const dense = r.book === "dense";
                  return (
                    <tr key={r.book} className={dense ? "is-dense" : "tf-ash"}>
                      {dense ? null : (
                        <th scope="rowgroup" rowSpan={2} className="en-scen">
                          {label.title}
                          <span className="tf-ash">{label.sub}</span>
                        </th>
                      )}
                      <td>{dense ? "Dense + slab" : "BTreeMap"}</td>
                      <td>
                        <Bar row={r} scale={scale} />
                      </td>
                      <td className="en-num">{micros(r.p50)}</td>
                      <td className="en-num">{micros(r.p99)}</td>
                      <td className="en-num">{micros(r.p999)}</td>
                      <td className="en-num">{micros(r.max)}</td>
                      <td className="en-num en-gain">
                        {dense && closed ? times(gain(s.baseline.ordersPerSec, s.dense.ordersPerSec)) : ""}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            );
          })}
        </table>
      </div>
      <p className="en-note tf-ash">
        Producer thread, inbound ring, engine thread, outbound ring, reader thread, after {int(h.warmup)} warm-up
        commands; each row is the median of {h.runs} runs. Closed loop keeps {int(h.window)} commands in flight and
        measures throughput, but stalls hide the commands that would have been sent. Open loop offers a fixed{" "}
        {millions(h.openRate)}/s and times each command from when it was meant to leave: both books keep up there, and
        the tail is OS scheduling on an unpinned, busy desktop rather than the book.
      </p>
    </div>
  );
}

function Determinism({ data }: { data: Bench }) {
  const d = data.determinism;
  const counts: Array<[string, string]> = [
    ["Commands", int(d.commands)],
    ["Log bytes", int(d.logBytes)],
    ["Events", int(d.events)],
    ["Trades", int(d.trades)],
    ["Resting at end", int(d.resting)],
    ["Sequence gaps", int(d.sequenceGaps)],
  ];
  return (
    <div className="tf-rule en-side" aria-label="Determinism proof" role="region">
      <div className="en-head">
        <h2 className="tf-h">Determinism proof</h2>
        <span className="tf-ash" style={{ marginLeft: "auto" }}>
          CI, every push
        </span>
      </div>
      <code className="en-cmd">{d.command}</code>
      <div className="tf-ash" style={{ marginTop: 12 }}>
        {int(d.commands / 1e6)}M commands, {d.runs.length} runs over both books, one hash
      </div>
      <div className="en-hash-row">
        <span className="en-hash" data-testid="determinism-hash">
          {d.hash}
        </span>
        <span className="tf-stamp">Identical ×{d.runs.length}</span>
      </div>
      <table className="en-runs" aria-label="Determinism runs">
        <colgroup>
          <col />
          <col style={{ width: 76 }} />
          <col style={{ width: 164 }} />
        </colgroup>
        <thead>
          <tr>
            <th scope="col">Run</th>
            <th scope="col">Book</th>
            <th scope="col" className="en-num">Hash</th>
          </tr>
        </thead>
        <tbody>
          {d.runs.map((r) => (
            <tr key={`${r.path}/${r.book}`}>
              <td>{r.path}</td>
              <td className="tf-ash">{r.book}</td>
              <td className="tf-bone en-num">{d.hash}</td>
            </tr>
          ))}
        </tbody>
      </table>
      {d.runs.some((r) => r.note) ? (
        <div className="tf-ash" style={{ marginTop: 6 }}>
          {d.runs
            .filter((r) => r.note)
            .map((r) => r.note)
            .join(" ")}
        </div>
      ) : null}
      <dl className="en-counts">
        {counts.map(([k, v]) => (
          <div key={k}>
            <dt className="tf-ash">{k}</dt>
            <dd>{v}</dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

function Changes({ data }: { data: Bench }) {
  const add = micro("add");
  const cancel = micro("cancel");
  const match = micro("match");
  const a = data.allocations;
  const L = data.layout;
  const cards: Array<{ t: string; d: string; m: string; b: string; a: string }> = [
    {
      t: "Price levels",
      d: `BTreeMap<Price, Level> became a dense array of ${int(L.windowTicks)} ticks a side with an occupancy bitmap and a best-price pointer.`,
      m: "Passive adds a second",
      b: millions(add.baseline),
      a: millions(add.dense),
    },
    {
      t: "Queue at a level",
      d: `VecDeque with a linear cancel scan became an intrusive linked list over one slab; an FxHashMap pre-sized for ${int(L.orderCapacity)} orders maps id to slot.`,
      m: "Cancels a second, scattered",
      b: millions(cancel.baseline),
      a: millions(cancel.dense),
    },
    {
      t: "Matching",
      d: "Walks from the best pointer and fills from the head of the list. Both books spend most of this path emitting the same events, so it gains least.",
      m: "Market orders a second",
      b: millions(match.baseline),
      a: millions(match.dense),
    },
    {
      t: "Allocation",
      d: "Slab and index are sized up front; after warm-up the hot path does not allocate while prices stay inside the window.",
      m: `Allocations, ${int(a.commands / 1000)}k commands`,
      b: int(a.baseline),
      a: int(a.dense),
    },
  ];
  return (
    <div style={{ minWidth: 0 }}>
      <div className="en-head" style={{ marginBottom: 4 }}>
        <h2 className="tf-h">What changed in the book</h2>
        <span className="tf-ash">Criterion medians, batches of 1,000 commands against 2,000 resting orders</span>
      </div>
      <div className="en-chg">
        {cards.map((c) => (
          <section key={c.t} className="en-card">
            <h3 className="tf-d en-card-t">{c.t}</h3>
            <p className="tf-bone en-card-d">{c.d}</p>
            <div className="en-card-m">
              <span className="tf-ash">{c.m}</span>
              <span className="en-card-v">
                <span className="tf-ash">{c.b} → </span>
                <b>{c.a}</b>
              </span>
            </div>
          </section>
        ))}
      </div>
    </div>
  );
}

function Machine({ data }: { data: Bench }) {
  const m = data.machine;
  const h = data.harness;
  const rows: Array<[string, string]> = [
    ["CPU", m.cpu],
    ["Cores", m.cores],
    ["OS", m.os],
    ["Toolchain", m.rust],
    ["Build", m.build],
    ["Pinning", `none, ${m.pinning}`],
    ["Harness", `${int(h.warmup / 1000)}k warm-up, median of ${h.runs}`],
    ["Histogram", "HDR, per command"],
    ["Measured", longIsoDate(data.measuredOn)],
  ];
  return (
    <div className="tf-rule en-side" role="region" aria-label="Machine">
      <div className="en-head" style={{ marginBottom: 4 }}>
        <h2 className="tf-h">Machine</h2>
        <span className="tf-ash" style={{ marginLeft: "auto" }}>
          desktop, under load
        </span>
      </div>
      <dl className="en-kvs" data-testid="machine">
        {rows.map(([k, v]) => (
          <div key={k} className="en-kv">
            <dt>{k}</dt>
            <dd>{v}</dd>
          </div>
        ))}
      </dl>
      <p className="en-note tf-ash">
        Measured on a desktop with other applications running, not an idle bench machine: absolute numbers are
        noisy, the ratios held across runs.
      </p>
    </div>
  );
}

/** The Engine page body: every figure comes from lib/benchmarks.ts. */
export function EngineReport({ data = BENCH }: { data?: Bench }) {
  return (
    <>
      <Lead data={data} />
      <div className="tf-section-rule" aria-hidden="true" />
      <Architecture data={data} />
      <section className="en-two en-band" aria-label="Benchmarks and determinism">
        <Benchmarks data={data} />
        <Determinism data={data} />
      </section>
      <section className="en-two en-band" aria-label="What changed and machine">
        <Changes data={data} />
        <Machine data={data} />
      </section>
      <div className="tf-foot" style={{ marginTop: 16 }}>
        Every figure comes from docs/benchmarks/results.md (load harness), ADR 0003 (criterion and allocation counts)
        and the release determinism test. None is sample data.
      </div>
    </>
  );
}
