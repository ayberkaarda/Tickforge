import Link from "next/link";
import { Masthead, type PageKey } from "./Masthead";
import { Today } from "./Today";

export interface PlanItem {
  title: string;
  text: string;
}

/**
 * A report page that ships in a later release: the shared masthead and the page's opening
 * (kicker, headline, deck, the stamp where the giant figure will stand), then what the page
 * will hold. It shows no figures, because none have been measured for it yet.
 */
export function LaterPage({
  current,
  kicker,
  headline,
  deck,
  plan,
}: {
  current: PageKey;
  kicker: string;
  headline: string;
  deck: string;
  plan: readonly PlanItem[];
}) {
  return (
    <div className="tf-page">
      <Masthead current={current}>
        <Today />
        <span className="tf-status" data-state="idle">
          <i aria-hidden="true" />
          Not live
        </span>
      </Masthead>

      <section className="tf-later" aria-label="Lead">
        <div style={{ minWidth: 0 }}>
          <div className="tf-d tf-kicker">{kicker}</div>
          <h1 className="tf-d tf-headline">{headline}</h1>
          <p className="tf-deck">{deck}</p>
        </div>
        <div className="tf-last" style={{ justifyContent: "flex-end", gap: 12 }}>
          <div className="tf-last-head">
            <span className="tf-d">Status</span>
          </div>
          <div>
            <span className="tf-stamp">Coming in a later release</span>
          </div>
          <div className="tf-last-meta">
            <span>
              Live today: the book, trades and match latency on the <Link href="/">Terminal</Link>.
            </span>
          </div>
        </div>
      </section>
      <div className="tf-section-rule" aria-hidden="true" />

      <h2 className="tf-h" style={{ marginBottom: 12 }}>
        What this page will hold
      </h2>
      <div className="tf-plan">
        {plan.map((p) => (
          <section key={p.title}>
            <h3 className="tf-label" style={{ color: "var(--tf-steel)", fontSize: 16 }}>
              {p.title}
            </h3>
            <p>{p.text}</p>
            <div className="tf-ghost" aria-hidden="true">
              Not yet measured
            </div>
          </section>
        ))}
      </div>

      <div className="tf-foot" style={{ marginTop: "auto" }}>
        This page fills in once its measurements exist; nothing here is sample data.
      </div>
    </div>
  );
}
