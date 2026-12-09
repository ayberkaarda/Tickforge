import { clockFull, midPx, px } from "@/lib/format";
import { Glyph } from "@/components/Glyph";
import { story } from "@/lib/story";
import { liveLatency } from "@/lib/stats";
import type { Runtime } from "./runtime";

/** Kicker, live headline and deck beside the giant last price. */
export function Lead({ rt, now }: { rt: Runtime; now: number }) {
  const { feed, session, stats } = rt;
  const book = feed.book;
  const bids = book.levels("buy");
  const asks = book.levels("sell");
  const mid = feed.mid();
  const center = feed.center();
  const lat = liveLatency(stats.latest);
  const s = story({
    state: feed.state,
    rejected: feed.rejected,
    ready: book.ready,
    bids,
    asks,
    mid: center?.price ?? null,
    last: feed.lastPrice,
    sweep: feed.sweep,
    ownSweep: feed.sweep ? session.isOwnEngineSeq(feed.sweep.engineSeq) : false,
    opsPerSec: stats.latest ? stats.latest.orders_per_sec : null,
    p99us: lat ? lat.l.p99_us : null,
    p99span: lat?.span ?? null,
    now,
  });
  const chg = feed.lastPrice !== null && feed.openPrice !== null ? feed.lastPrice - feed.openPrice : null;
  const up = chg === null || chg >= 0;

  return (
    <section className="tf-top" aria-label="Lead">
      <div style={{ minWidth: 0 }}>
        <div className={`tf-d tf-kicker${s.hot ? " tf-poured" : ""}`} data-tone={s.tone}>
          {s.kicker}
        </div>
        <h1 className={`tf-d tf-headline${s.hot ? " tf-poured" : ""}`} aria-live="polite">
          {s.headline}
        </h1>
        <p className="tf-deck">{s.deck}</p>
      </div>
      <div className="tf-last">
        <div className="tf-last-head">
          <span className="tf-d">Last trade</span>
          <span>{feed.tape[0] ? clockFull(feed.tape[0].at) : ""}</span>
        </div>
        <div className={`tf-last-px${s.hot ? " tf-poured" : ""}`} data-testid="last-price">
          {feed.lastPrice !== null ? px(feed.lastPrice) : "—"}
        </div>
        <div className="tf-last-meta">
          <span>
            <span style={{ color: up ? "var(--tf-straw)" : "var(--tf-quench)" }}>
              <Glyph kind={up ? "up" : "down"} label={up ? "up" : "down"} />
            </span>{" "}
            <span className="tf-steel">{chg === null ? "—" : `${chg >= 0 ? "+" : "−"}${px(Math.abs(chg))}`}</span> session
          </span>
          <span>
            Spread{" "}
            <span className="tf-steel">
              {book.bestAsk() !== null && book.bestBid() !== null ? px(book.bestAsk()! - book.bestBid()!) : "—"}
            </span>
          </span>
          <span>
            Mid <span className="tf-steel">{mid !== null ? midPx(mid) : "—"}</span>
          </span>
        </div>
      </div>
    </section>
  );
}
