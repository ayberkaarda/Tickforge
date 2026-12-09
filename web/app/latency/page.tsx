import type { Metadata } from "next";
import { connection } from "next/server";
import { LatencyLab } from "@/components/latency/LatencyLab";
import { BeforeAfter, ClosedOpen, Flamegraphs } from "@/components/latency/Recorded";
import { listFlameReleases } from "@/lib/flamegraphs";

export const metadata: Metadata = { title: "Latency lab · Tickforge" };

export default async function LatencyPage({ searchParams }: { searchParams: Promise<Record<string, string | string[] | undefined>> }) {
  // Rendered per request so the CSP nonce reaches the page's scripts, and so the
  // flamegraph releases on disk are read as they are now.
  await connection();
  const releases = listFlameReleases();
  const asked = (await searchParams).release;
  const current = releases.find((r) => r.version === asked) ?? releases[0] ?? null;

  return (
    <LatencyLab release={releases[0]?.version ?? null}>
      <section className="en-two en-band lb-recorded" aria-label="Recorded comparisons">
        <BeforeAfter />
        <ClosedOpen />
      </section>
      <Flamegraphs releases={releases} current={current} />
      <div className="tf-foot" style={{ marginTop: 16 }}>
        Live panels poll the gateway&apos;s /latency each second. The comparisons come from the load harness in
        docs/benchmarks/results.md and the flamegraphs from scripts/flamegraph.sh, one directory per release. None is
        sample data.
      </div>
    </LatencyLab>
  );
}
