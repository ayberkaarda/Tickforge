"use client";

import { Glyph } from "@/components/Glyph";
import { useEffect, useRef, useState } from "react";
import type { MarketFeed } from "@/lib/feed";
import { clockShort, fmt, px } from "@/lib/format";
import { POUR } from "@/lib/heat";

const ROW = 20;

/** Trades newest first, set column by column like a newspaper. */
export function Tape({ feed, now }: { feed: MarketFeed; now: number }) {
  const ref = useRef<HTMLDivElement>(null);
  const [fit, setFit] = useState({ rows: 7, cols: 3 });

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const ro = new ResizeObserver(() => {
      const rows = Math.max(1, Math.floor(el.clientHeight / ROW));
      const cols = el.clientWidth < 480 ? 1 : 3;
      setFit((f) => (f.rows === rows && f.cols === cols ? f : { rows, cols }));
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const sw = feed.sweep;
  const hotId = sw && now - sw.at < POUR.done ? sw.id : -1;
  const trades = feed.tape.slice(0, fit.rows * fit.cols);
  const cols = Array.from({ length: fit.cols }, (_, c) => trades.slice(c * fit.rows, (c + 1) * fit.rows));

  return (
    <div className="tf-tape">
      <div className="tf-panel-head" style={{ marginBottom: 4, gap: "4px 14px" }}>
        <h2 className="tf-h">Trades, newest first</h2>
        <span className="tf-ash">
          <Glyph kind="up" /> buyer took the offer, <Glyph kind="down" /> seller hit the bid
        </span>
      </div>
      <div className="tf-tape-cols" ref={ref} data-testid="tape">
        {trades.length === 0 ? <div className="tf-ash">No trades yet.</div> : null}
        {trades.length === 0 ? null : cols.map((rows, c) => (
          <div key={c} style={{ minWidth: 0 }}>
            {rows.map((t) => (
              <div
                key={t.key}
                className={`tf-trade${t.sweepId !== null ? " is-sweep" : ""}${t.sweepId === hotId ? " is-hot" : ""}`}
              >
                <span>
                  <Glyph kind={t.aggressor === "buy" ? "up" : "down"} label={t.aggressor === "buy" ? "buyer took" : "seller hit"} />
                </span>
                <span>{clockShort(t.at)}</span>
                <span>{px(t.price)}</span>
                <span>{fmt(t.qty)}</span>
              </div>
            ))}
          </div>
        ))}
      </div>
    </div>
  );
}
