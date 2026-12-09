"use client";

import { useEffect, useState, type ReactNode } from "react";
import { Masthead } from "@/components/Masthead";
import { Today } from "@/components/Today";
import { clockFull, fmt, us } from "@/lib/format";
import { LabPoller, labLead, rank, type LabState } from "@/lib/latency";
import { Histogram, LadderTable, RingDial, SeriesChart } from "./charts";

const STATUS: Record<LabState, string> = { connecting: "Connecting", live: "Live", offline: "Offline" };

/** One poller per page; re-renders after every response or failure. */
function useLab(): LabPoller {
  const [poller] = useState(() => new LabPoller());
  const [, setVersion] = useState(0);
  useEffect(() => {
    const off = poller.onChange(() => setVersion(poller.version));
    poller.start();
    return () => {
      off();
      poller.stop();
    };
  }, [poller]);
  return poller;
}

/**
 * The Latency lab: masthead, lead and the live panels from the gateway's /latency, then
 * whatever the server renders below (the recorded comparisons and flamegraphs).
 */
export function LatencyLab({ release, children }: { release: string | null; children?: ReactNode }) {
  const poller = useLab();
  const lab = poller.latest;
  const state = poller.state;
  const lead = labLead(lab, state, poller.lastOkAt, clockFull);
  const win = lab && lab.window.count > 0 ? lab.window : null;
  const p99 = rank(win, "p99");
  const windowS = lab?.window_s ?? 10;
  const noData = state === "offline" && !lab ? "Gateway not answering" : state === "connecting" ? "Waiting for the gateway" : null;

  return (
    <div className="tf-page" data-lab={state}>
      <Masthead current="latency">
        {release ? <span className="tf-context">Release {release}</span> : null}
        <Today />
        <span className="tf-status" data-state={state} role="status" aria-label={`Gateway ${STATUS[state]}`}>
          <i aria-hidden="true" />
          {STATUS[state]}
        </span>
      </Masthead>

      <section className="tf-top" aria-label="Lead">
        <div style={{ minWidth: 0 }}>
          <div className="tf-d tf-kicker" data-tone={state === "offline" && lab ? "story" : undefined}>
            {lead.kicker}
          </div>
          <h1 className="tf-d tf-headline">{lead.headline}</h1>
          <p className="tf-deck">{lead.deck}</p>
        </div>
        <div className="tf-last">
          <div className="tf-last-head">
            <span className="tf-d">p99, last {windowS} s</span>
            <span>service time</span>
          </div>
          <div className="en-giant" data-testid="headline-p99">
            <span>{p99 ? us(p99.us) : "—"}</span>
            <span className="en-giant-unit">µs</span>
          </div>
          <div className="tf-last-meta">
            <span>
              p50 <span className="tf-steel">{win ? us(rank(win, "p50")?.us ?? 0) : "—"}</span>
            </span>
            <span>
              p99.9 <span className="tf-steel">{win ? us(rank(win, "p99.9")?.us ?? 0) : "—"}</span>
            </span>
            <span>
              <span className="tf-steel">{lab ? fmt(lab.window.count) : "—"}</span> commands
            </span>
            <span>
              <span className="tf-steel">{lab ? fmt(lab.orders_per_sec) : "—"}</span> orders a second
            </span>
          </div>
        </div>
      </section>
      <div className="tf-section-rule" aria-hidden="true" />

      <section className="en-two" aria-label="Latency histogram and percentile ladder">
        <div style={{ minWidth: 0 }}>
          <div className="en-head">
            <h2 className="tf-h">Latency histogram</h2>
            <span className="tf-ash">HDR buckets, five an octave; µs on log2, count on log10</span>
            <span className="en-legend tf-ash">
              <span>
                <i style={{ background: "var(--tf-heat-3)" }} />
                Last {windowS} s
              </span>
              <span
                data-off={poller.previous && poller.previous.count > 0 ? undefined : "true"}
                title={poller.previous ? (poller.previous.count > 0 ? undefined : "No commands in the previous window") : "Shown once the window has turned over"}
              >
                <i className="lb-key-prev" />
                Previous {windowS} s
              </span>
            </span>
          </div>
          <Histogram
            lab={lab}
            previous={poller.previous}
            empty={noData ?? (lab && lab.cumulative.count > 0 ? `No commands in the last ${windowS} s` : "No commands yet")}
          />
        </div>
        <div className="tf-rule en-side" role="region" aria-label="Percentile ladder">
          <div className="en-head">
            <h2 className="tf-h">Percentile ladder</h2>
            <span className="tf-ash" style={{ marginLeft: "auto" }}>
              µs; commands slower than each
            </span>
          </div>
          <LadderTable lab={lab} />
          <p className="en-note tf-ash">
            Each rank is a latency and the number of commands that took longer. The steps under the histogram put the
            same ranks on its axis.
          </p>
        </div>
      </section>

      <section className="en-two en-band" aria-label="Latency over time and ring occupancy">
        <div style={{ minWidth: 0 }}>
          <div className="en-head">
            <h2 className="tf-h">Latency over time</h2>
            <span className="tf-ash">Each second of the last two minutes, µs on log2</span>
            <span className="en-legend tf-ash" aria-hidden="true">
              <span>
                <svg width="22" height="10" className="lb-svg">
                  <line x1="0" x2="22" y1="5" y2="5" className="lb-l50" />
                </svg>
                p50
              </span>
              <span>
                <svg width="22" height="10" className="lb-svg">
                  <line x1="0" x2="22" y1="5" y2="5" className="lb-l99" />
                </svg>
                p99
              </span>
              <span>
                <svg width="22" height="10" className="lb-svg">
                  <line x1="0" x2="22" y1="5" y2="5" className="lb-l999" />
                </svg>
                p99.9
              </span>
            </span>
          </div>
          <SeriesChart lab={lab} empty={noData ?? "No commands in two minutes"} />
          <p className="tf-ash lb-under">The strip under the axis is commands each second, hotter for more; idle seconds stay cold and break the lines.</p>
        </div>
        <div className="tf-rule en-side" role="region" aria-label="Ring occupancy">
          <div className="en-head">
            <h2 className="tf-h">Ring occupancy</h2>
            <span className="tf-ash" style={{ marginLeft: "auto" }}>
              peak over the last second
            </span>
          </div>
          <div className="lb-dials">
            <RingDial name="Inbound" what="gateway to engine, commands" ring={lab?.rings.inbound ?? null} />
            <RingDial name="Outbound" what="engine to gateway, events" ring={lab?.rings.outbound ?? null} />
          </div>
          <p className="en-note tf-ash">
            64 segments a ring, lit to the peak occupancy; any occupancy lights one. The straw tick marks the high water
            since the gateway started.
          </p>
        </div>
      </section>

      {children}
    </div>
  );
}
