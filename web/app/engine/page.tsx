import type { Metadata } from "next";
import { connection } from "next/server";
import { EngineReport } from "@/components/engine/EngineReport";
import { Masthead } from "@/components/Masthead";
import { Today } from "@/components/Today";
import { BENCH, longIsoDate } from "@/lib/benchmarks";

export const metadata: Metadata = { title: "Engine · Tickforge" };

export default async function EnginePage() {
  // Rendered per request so the CSP nonce reaches the page's scripts.
  await connection();
  return (
    <div className="tf-page">
      <Masthead current="engine">
        <span className="tf-context">Bench run {longIsoDate(BENCH.measuredOn)}</span>
        <Today />
        <span className="tf-status" data-state="idle">
          <i aria-hidden="true" />
          Recorded
        </span>
      </Masthead>
      <EngineReport />
    </div>
  );
}
