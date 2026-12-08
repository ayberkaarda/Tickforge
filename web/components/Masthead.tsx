import Link from "next/link";
import type { ReactNode } from "react";

export type PageKey = "terminal" | "latency" | "engine";

const TABS: ReadonlyArray<{ key: PageKey; href: string; label: string }> = [
  { key: "terminal", href: "/", label: "Terminal" },
  { key: "latency", href: "/latency", label: "Latency lab" },
  { key: "engine", href: "/engine", label: "Engine" },
];

/** Crucible mark: four stacked ingots along the heat ramp. */
function Mark() {
  return (
    <svg width="26" height="26" viewBox="0 0 22 22" aria-hidden="true">
      <path d="M2 17h18l-2 4H4Z" fill="#3a3631" />
      <path d="M5 12h12l-1.5 4h-9Z" fill="#d64a1c" />
      <path d="M7 7h8l-1 4H8Z" fill="#f78c2c" />
      <path d="M9 2h4l-.6 4h-2.8Z" fill="#ffeecc" />
    </svg>
  );
}

/** Shared masthead: wordmark, page tabs, a right cluster per page, the double rule. */
export function Masthead({ current, children }: { current: PageKey; children?: ReactNode }) {
  return (
    <>
      <header className="tf-mast">
        <Link href="/" className="tf-brand" aria-label="Tickforge terminal">
          <Mark />
          <span className="tf-d tf-wordmark">Tickforge</span>
        </Link>
        <nav aria-label="Pages" className="tf-tabs">
          {TABS.map((t) => (
            <Link key={t.key} href={t.href} className="tf-tab" aria-current={t.key === current ? "page" : undefined}>
              {t.label}
            </Link>
          ))}
        </nav>
        <div className="tf-mast-right">{children}</div>
      </header>
      <div className="tf-mast-rule" aria-hidden="true" />
    </>
  );
}
