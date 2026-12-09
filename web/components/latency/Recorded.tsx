import Link from "next/link";
import { scenarioLabel } from "@/components/engine/EngineReport";
import { BENCH, longIsoDate, micros, millions, times } from "@/lib/benchmarks";
import { beforeAfter, closedVsOpen, hiddenRatio, recordedAxis, type Pair } from "@/lib/comparisons";
import { flameUrl, type FlameRelease } from "@/lib/flamegraphs";
import { logPos, octaveLabel, octaveTicks, type LogAxis } from "@/lib/latency";

const pct = (p: number) => `${(p * 100).toFixed(2)}%`;
const int = (n: number) => n.toLocaleString("en-US");

function Grid({ ax, ticks }: { ax: LogAxis; ticks: number[] }) {
  return (
    <>
      {ticks.map((t) => (
        <i key={t} className="lb-gl" style={{ left: pct(logPos(t, ax)) }} />
      ))}
    </>
  );
}

function AxisRow({ ax, ticks }: { ax: LogAxis; ticks: number[] }) {
  return (
    <div className="lb-db-row lb-db-axis" aria-hidden="true">
      <span />
      <div className="lb-track">
        {ticks.map((t, i) => (
          <span
            key={t}
            className={`lb-db-tick${i % 2 ? " is-minor" : ""}`}
            style={{ left: pct(logPos(t, ax)), transform: i === 0 ? "none" : i === ticks.length - 1 ? "translateX(-100%)" : undefined }}
          >
            {octaveLabel(t)}
          </span>
        ))}
      </div>
      <span />
    </div>
  );
}

/** Before as a ring, after as a dot, joined on a log2 µs track. */
function Dumbbell({ p, ax, ticks }: { p: Pair; ax: LogAxis; ticks: number[] }) {
  const a = logPos(p.a, ax);
  const b = logPos(p.b, ax);
  return (
    <div className="lb-db-row">
      <span className="tf-bone">{p.label}</span>
      <div className="lb-track">
        <Grid ax={ax} ticks={ticks} />
        <span className="lb-seg" style={{ left: pct(Math.min(a, b)), width: pct(Math.abs(b - a)) }} />
        <span className="lb-ring" style={{ left: pct(a) }} />
        <span className="lb-dot" style={{ left: pct(b) }} />
      </div>
      <span className="lb-vals">
        <span className="tf-ash">{micros(p.a)} → </span>
        {micros(p.b)}
      </span>
    </div>
  );
}

export function BeforeAfter() {
  const ax = recordedAxis();
  const ticks = octaveTicks(ax, 8);
  const groups = beforeAfter();
  const closed = groups.find((g) => g.mode.startsWith("closed"));
  const c50 = closed?.pairs.find((p) => p.label === "p50");
  const c999 = closed?.pairs.find((p) => p.label === "p99.9");
  return (
    <div style={{ minWidth: 0 }} role="region" aria-label="Before and after">
      <div className="en-head">
        <h2 className="tf-h">Before and after</h2>
        <span className="tf-ash">Load harness, µs per command, log2</span>
        <span className="en-legend tf-ash">
          <span>
            <i className="lb-key-ring" />
            BTreeMap, before P5
          </span>
          <span>
            <i className="lb-key-dot" />
            Dense + slab, after
          </span>
        </span>
      </div>
      <div className="lb-db" data-testid="before-after">
        <div className="lb-db-row lb-db-head">
          <span />
          <span />
          <span className="tf-ash lb-vals">before → after</span>
        </div>
        {groups.map((g) => {
          const l = scenarioLabel(g.mode, g.idle);
          return (
            <div key={`${g.mode}/${g.idle}`} className="lb-db-group">
              <div className="lb-db-title">
                <span className="tf-steel">{l.title}</span> <span className="tf-ash">{l.sub}</span>
              </div>
              {g.pairs.map((p) => (
                <Dumbbell key={p.label} p={p} ax={ax} ticks={ticks} />
              ))}
            </div>
          );
        })}
        <AxisRow ax={ax} ticks={ticks} />
      </div>
      {c50 && c999 ? (
        <p className="en-note tf-ash">
          Closed loop, the median falls from {micros(c50.a)} to {micros(c50.b)} µs while p99.9 rises from{" "}
          {micros(c999.a)} to {micros(c999.b)}. Open loop at {millions(BENCH.harness.openRate)}/s neither book is the
          bottleneck, and the tail is OS scheduling on an unpinned desktop, as the Engine page notes. Each row is the
          median of {BENCH.harness.runs} runs measured {longIsoDate(BENCH.measuredOn)}.
        </p>
      ) : null}
    </div>
  );
}

/** Closed loop as a tick, open loop as a square; hatched where the open loop sees more. */
function OmissionRow({ p, ax, ticks }: { p: Pair; ax: LogAxis; ticks: number[] }) {
  const a = logPos(p.a, ax);
  const b = logPos(p.b, ax);
  const hidden = hiddenRatio(p);
  return (
    <div className="lb-db-row lb-co-row">
      <span className="tf-bone">{p.label}</span>
      <div className="lb-track">
        <Grid ax={ax} ticks={ticks} />
        {b > a ? (
          <span className="lb-hidden" style={{ left: pct(a), width: pct(b - a) }} />
        ) : (
          <span className="lb-seg" style={{ left: pct(b), width: pct(a - b) }} />
        )}
        <span className="lb-closed" style={{ left: pct(a) }} />
        <span className="lb-open" style={{ left: pct(b) }} />
      </div>
      <span className="lb-vals">
        <span className="tf-ash">{micros(p.a)} → </span>
        {micros(p.b)}
      </span>
      <span className="lb-ratio">{hidden ?? <span className="tf-ash">—</span>}</span>
    </div>
  );
}

export function ClosedOpen() {
  const ax = recordedAxis();
  const ticks = octaveTicks(ax, 8);
  const books = closedVsOpen();
  if (!books.length) return null;
  const base = books[0];
  const p50 = base.pairs.find((p) => p.label === "p50")!;
  const p999 = base.pairs.find((p) => p.label === "p99.9")!;
  return (
    <div className="tf-rule en-side" role="region" aria-label="Coordinated omission">
      <div className="en-head">
        <h2 className="tf-h">Coordinated omission</h2>
        <span className="en-legend tf-ash">
          <span>
            <i className="lb-key-closed" />
            Closed loop
          </span>
          <span>
            <i className="lb-key-open" />
            Open loop
          </span>
          <span>
            <i className="lb-key-hidden" />
            Hidden
          </span>
        </span>
      </div>
      <div className="lb-db lb-co" data-testid="omission">
        <div className="lb-db-row lb-co-row lb-db-head">
          <span />
          <span />
          <span className="tf-ash lb-vals">closed → open</span>
          <span className="tf-ash lb-ratio">ratio</span>
        </div>
        {books.map((b) => (
          <div key={b.book} className="lb-db-group">
            <div className="lb-db-title">
              <span className="tf-steel">{b.book === "dense" ? "Dense + slab" : "BTreeMap"}</span>{" "}
              <span className="tf-ash">
                {millions(b.closed.ordersPerSec)} closed, {millions(b.open.ordersPerSec)} open, busy-spin
              </span>
            </div>
            {b.pairs.map((p) => (
              <OmissionRow key={p.label} p={p} ax={ax} ticks={ticks} />
            ))}
          </div>
        ))}
        <div className="lb-db-row lb-co-row lb-db-axis" aria-hidden="true">
          <span />
          <div className="lb-track">
            {ticks.map((t, i) => (
              <span
                key={t}
                className={`lb-db-tick${i % 2 ? " is-minor" : ""}`}
                style={{ left: pct(logPos(t, ax)), transform: i === 0 ? "none" : i === ticks.length - 1 ? "translateX(-100%)" : undefined }}
              >
                {octaveLabel(t)}
              </span>
            ))}
          </div>
          <span />
          <span />
        </div>
      </div>
      <p className="en-note tf-ash">
        Same book, same idle strategy. The closed loop keeps {int(BENCH.harness.window)} commands in flight and times
        each from when it was sent: its median is queueing ({micros(p50.a)} µs on the BTreeMap book), but during a stall
        it stops sending, so the stall reaches only the commands already out. Its p99.9 reads {micros(p999.a)} µs where
        the open loop, timing each command from when it was meant to leave, measures {micros(p999.b)}. The ratio is open
        over closed where the open loop sees more. The two runs also differ in offered load, so the gap is method and
        load together.
      </p>
    </div>
  );
}

export function Flamegraphs({ releases, current }: { releases: readonly FlameRelease[]; current: FlameRelease | null }) {
  if (!current) {
    return (
      <section className="en-band" aria-label="Flamegraphs">
        <div className="en-head">
          <h2 className="tf-h">Where the time goes</h2>
        </div>
        <p className="tf-empty">
          No flamegraphs are recorded for this build. Run <code>bash scripts/flamegraph.sh</code> to write them for the
          current release.
        </p>
      </section>
    );
  }
  const before = current.books.find((b) => b.name === "baseline");
  const after = current.books.find((b) => b.name === "dense");
  return (
    <section className="en-band" aria-label="Flamegraphs" data-testid="flamegraphs" id="flamegraphs">
      <div className="en-head">
        <h2 className="tf-h">Where the time goes</h2>
        <span className="tf-ash">CPU flamegraphs of the seeded replay through each book, one thread, no rings</span>
        {releases.length > 1 ? (
          <nav className="lb-releases" aria-label="Release">
            {releases.map((r) => (
              <Link
                key={r.version}
                href={`/latency?release=${encodeURIComponent(r.version)}#flamegraphs`}
                aria-current={r.version === current.version ? "page" : undefined}
                scroll={false}
              >
                {r.version}
              </Link>
            ))}
          </nav>
        ) : (
          <span className="tf-ash" style={{ marginLeft: "auto" }}>
            Release <span className="tf-steel">{current.version}</span>
          </span>
        )}
      </div>
      <div className="lb-flame-meta tf-ash">
        <span>
          Seed <span className="tf-bone">{current.seed}</span>
        </span>
        <span>
          <span className="tf-steel">{int(current.commands)}</span> commands × {int(current.rounds)} rounds
        </span>
        <span>sampled at {current.frequency_hz} Hz</span>
        {before && after ? (
          <span>
            ns a command, profiler attached{" "}
            <span className="tf-steel">
              {before.ns_per_command} → {after.ns_per_command}
            </span>{" "}
            ({times(before.ns_per_command / after.ns_per_command)})
          </span>
        ) : null}
      </div>
      <div className="lb-flames">
        {current.books.map((b) => (
          <figure key={b.name} className="lb-flame">
            <figcaption>
              <span className="tf-d en-sub">{b.title}</span>
              <span className="tf-ash">
                <span className="tf-steel">{int(b.samples)}</span> samples ·{" "}
                <span className="tf-steel">{b.ns_per_command}</span> ns a command
              </span>
              <a href={flameUrl(current, b)} className="lb-open-link">
                Open full size
              </a>
            </figcaption>
            {/* A plain image: the SVG's own scripts never run here (the page CSP has object-src 'none'). */}
            {/* eslint-disable-next-line @next/next/no-img-element */}
            <img
              src={flameUrl(current, b)}
              alt={`CPU flamegraph of the ${b.title.toLowerCase()}, ${int(b.samples)} samples. Each box is a function, its width the share of samples spent in it and the functions it called.`}
              decoding="async"
            />
          </figure>
        ))}
      </div>
    </section>
  );
}
