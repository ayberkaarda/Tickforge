"use client";

import { Glyph } from "@/components/Glyph";
import { useEffect, useRef, useState } from "react";
import { Masthead } from "@/components/Masthead";
import { fonts, sizeCanvas } from "@/lib/draw/canvas";
import { DepthRenderer } from "@/lib/draw/depth-renderer";
import { LadderRenderer } from "@/lib/draw/ladder-renderer";
import { fmt, midPx, px } from "@/lib/format";
import { Today } from "@/components/Today";
import { pour, POUR, rgb } from "@/lib/heat";
import { createRuntime, perfProbe, recordFrame, type Runtime } from "./runtime";
import { Lead } from "./Lead";
import { LatencyPanel, ThroughputPanel } from "./StatsPanels";
import { Tape } from "./Tape";
import { Slip } from "./Slip";

const STATUS_LABEL = { idle: "Idle", connecting: "Connecting", live: "Live", resyncing: "Resync", offline: "Offline" } as const;

/**
 * Re-render every `ms` (the spec's 200 ms data tick) and right after order-session events.
 * Returns the wall time of the render, so render output stays a function of state.
 */
function useTick(rt: Runtime, ms: number): number {
  const [now, setNow] = useState(0);
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), ms);
    let raf = 0;
    const off = rt.session.onChange(() => {
      if (!raf)
        raf = requestAnimationFrame(() => {
          raf = 0;
          setNow(Date.now());
        });
    });
    return () => {
      clearInterval(id);
      off();
      if (raf) cancelAnimationFrame(raf);
    };
  }, [rt, ms]);
  return now;
}

function useReducedMotion(): React.RefObject<boolean> {
  const ref = useRef(false);
  useEffect(() => {
    const mq = window.matchMedia("(prefers-reduced-motion: reduce)");
    ref.current = mq.matches;
    const on = () => (ref.current = mq.matches);
    mq.addEventListener("change", on);
    return () => mq.removeEventListener("change", on);
  }, []);
  return ref;
}

export function Terminal({ wsUrl, wsPort }: { wsUrl: string | null; wsPort: number }) {
  const [rt] = useState(() => createRuntime(wsUrl, wsPort));
  const rootRef = useRef<HTMLDivElement>(null);
  const depthRef = useRef<HTMLCanvasElement>(null);
  const askRef = useRef<HTMLCanvasElement>(null);
  const bidRef = useRef<HTMLCanvasElement>(null);
  const reduce = useReducedMotion();
  const now = useTick(rt, 200);

  useEffect(() => {
    rt.feed.start();
    rt.session.start();
    rt.stats.start();
    return () => {
      rt.feed.stop();
      rt.session.stop();
      rt.stats.stop();
    };
  }, [rt]);

  // One animation loop draws every canvas and drives the pour colour; React is not involved.
  useEffect(() => {
    const depth = new DepthRenderer();
    const asks = new LadderRenderer();
    const bids = new LadderRenderer();
    const perf = perfProbe();
    let raf = 0;
    let lastT = performance.now();
    let ownVersion = -1;
    let ownPrices: Array<{ price: number }> = [];
    let ownBid = new Set<number>();
    let ownAsk = new Set<number>();
    let ink = "";
    let glow = "";

    const frame = (t: number) => {
      raf = requestAnimationFrame(frame);
      const dt = Math.min(100, t - lastT);
      lastT = t;
      const start = performance.now();
      const now = Date.now();
      const { feed, session } = rt;
      const book = feed.book;
      const f = fonts();
      const red = reduce.current;

      if (session.version !== ownVersion) {
        ownVersion = session.version;
        const open = session.openOrders();
        ownPrices = open.map((o) => ({ price: o.price }));
        ownBid = new Set(open.filter((o) => o.side === "buy").map((o) => o.price));
        ownAsk = new Set(open.filter((o) => o.side === "sell").map((o) => o.price));
      }

      const bl = book.levels("buy");
      const al = book.levels("sell");
      const ds = depthRef.current && sizeCanvas(depthRef.current);
      const c = feed.center();
      const midLabel = c ? `${c.kind === "mid" ? "Mid" : c.kind === "last" ? "Last" : "Best"} ${midPx(c.price)}` : "";
      if (ds) depth.draw(ds, f, { bids: bl, asks: al, mid: c?.price ?? null, midLabel, own: ownPrices, sweep: feed.sweep, now, dt, reduce: red });

      const as = askRef.current && sizeCanvas(askRef.current);
      const bs = bidRef.current && sizeCanvas(bidRef.current);
      const na = as ? LadderRenderer.rows(as.H) : 0;
      const nb = bs ? LadderRenderer.rows(bs.H) : 0;
      let qmax = 1;
      for (let i = 0; i < na && i < al.length; i++) qmax = Math.max(qmax, al[i].qty);
      for (let i = 0; i < nb && i < bl.length; i++) qmax = Math.max(qmax, bl[i].qty);
      const common = { sweep: feed.sweep, qmax, now, dt, reduce: red };
      if (as) asks.draw(as, f, { side: "sell", levels: al, oppositeBest: book.bestBid(), own: ownAsk, ...common });
      if (bs) bids.draw(bs, f, { side: "buy", levels: bl, oppositeBest: book.bestAsk(), own: ownBid, ...common });

      // Headline, last price and swept trades read their colour from these variables.
      const age = feed.sweep ? now - feed.sweep.at : Infinity;
      const P = pour(age);
      const nextInk = age < POUR.done ? rgb(P.c) : "var(--tf-steel)";
      const nextGlow = !red && P.g > 0.02 && age < POUR.done ? `0 0 ${Math.round(28 * P.g)}px rgba(255,170,80,${(0.55 * P.g).toFixed(3)})` : "none";
      const root = rootRef.current;
      if (root && nextInk !== ink) root.style.setProperty("--tf-pour-ink", (ink = nextInk));
      if (root && nextGlow !== glow) root.style.setProperty("--tf-pour-glow", (glow = nextGlow));

      recordFrame(perf, dt, start, performance.now());
    };
    raf = requestAnimationFrame(frame);
    return () => cancelAnimationFrame(raf);
  }, [rt, reduce]);

  const { feed, session, stats } = rt;
  const book = feed.book;
  const bestBid = book.bestBid();
  const bestAsk = book.bestAsk();
  const spread = bestBid !== null && bestAsk !== null ? px(bestAsk - bestBid) : "—";
  const swAge = feed.sweep ? now - feed.sweep.at : Infinity;
  const hot = swAge < POUR.done;

  return (
    <div
      ref={rootRef}
      className="tf-page"
      data-feed={feed.state}
      data-session={session.state}
      data-levels={book.levels("buy").length + book.levels("sell").length}
    >
      <Masthead current="terminal">
        <span className="tf-context" title="One instrument is listed">
          TKF-USD
        </span>
        <Today />
        <span>
          Seq <span className="tf-steel">{book.seq !== null ? fmt(book.seq) : "—"}</span>
        </span>
        <span className="tf-status" data-state={feed.state} role="status" aria-label={`Market data ${STATUS_LABEL[feed.state]}`}>
          <i aria-hidden="true" />
          {STATUS_LABEL[feed.state]}
        </span>
      </Masthead>

      <Lead rt={rt} now={now} />
      <div className="tf-section-rule" aria-hidden="true" />

      <main className="tf-body">
        <div className="tf-col tf-lead">
          <div className="tf-panel-head">
            <h2 className="tf-h">Depth around the mid</h2>
            <span className="tf-ash">Cumulative lots, 16 ticks a side, heat = size at the level</span>
            <span className="tf-legend">
              <span>
                <i className="tf-swatch" aria-hidden="true" />
                Bids
              </span>
              <span>
                <i className="tf-swatch is-hatched" aria-hidden="true" />
                Offers
              </span>
              <span>
                <span className="tf-steel">
                  <Glyph kind="own" />
                </span>{" "}
                Yours
              </span>
            </span>
          </div>
          <div className="tf-depth">
            <canvas
              ref={depthRef}
              role="img"
              aria-label="Cumulative depth: bids solid left of mid, offers hatched right of mid, each tick coloured by the heat of its resting size"
            />
          </div>
          <div className="tf-mid-row">
            <ThroughputPanel stats={stats} tradesLastSecond={feed.tradesInLast(1000)} />
            <LatencyPanel stats={stats} />
          </div>
          <Tape feed={feed} now={now} />
        </div>

        <div className="tf-col tf-rule tf-book" aria-label="Order book">
          <div className="tf-panel-head">
            <h2 className="tf-h">The book</h2>
            <span className="tf-ash" style={{ marginLeft: "auto" }}>
              Tick 0.01
            </span>
          </div>
          <div className="tf-colhead tf-book-head">
            <span>Price</span>
            <span>Size</span>
            <span />
            <span>Total</span>
          </div>
          <div className="tf-ladder-label tf-label">
            Offered&nbsp;<Glyph kind="up" />&nbsp;hatched
          </div>
          <div className="tf-ladder">
            <canvas ref={askRef} role="img" aria-label={`Offers, best ${bestAsk !== null ? px(bestAsk) : "none"}, hatched bars`} />
          </div>
          <div className="tf-spread">
            <b className={hot ? "tf-poured" : undefined}>{feed.lastPrice !== null ? px(feed.lastPrice) : "—"}</b>
            <span className="tf-ash" style={{ marginLeft: "auto" }}>
              Spread
            </span>
            <span>{spread}</span>
          </div>
          <div className="tf-ladder-label tf-label">
            Bid&nbsp;<Glyph kind="bid" />&nbsp;solid
          </div>
          <div className="tf-ladder">
            <canvas ref={bidRef} role="img" aria-label={`Bids, best ${bestBid !== null ? px(bestBid) : "none"}, solid bars`} />
          </div>
        </div>

        <Slip rt={rt} now={now} />
      </main>

      <div className="tf-foot">
        Live from the gateway: book conflated every 50 ms, /stats each second; latency over the last 10 s, shaped from its percentiles. Ticks of 0.01, sizes in lots.
      </div>
    </div>
  );
}
