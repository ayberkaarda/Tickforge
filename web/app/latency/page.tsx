import type { Metadata } from "next";
import { connection } from "next/server";
import { LaterPage } from "@/components/LaterPage";

export const metadata: Metadata = { title: "Latency lab · Tickforge" };

export default async function LatencyPage() {
  await connection();
  return (
    <LaterPage
      current="latency"
      kicker="Latency report"
      headline="The latency lab opens with the load harness"
      deck="It will replay the same open-loop load against each release and stamp every order with the time it was meant to leave, so stalls count in full. Until then the Terminal shows the gateway's own service-time percentiles."
      plan={[
        { title: "Latency histogram", text: "HDR buckets, five per octave on a log2 µs axis, count on log10, the previous release as a dashed outline." },
        { title: "Percentile ladder", text: "p50 to max with the number of orders slower than each rank, on the histogram's axis." },
        { title: "Latency over time", text: "p50, p99 and p99.9 each second, told apart by weight and dash, with sweeps marked as bands." },
        { title: "Ring occupancy", text: "Inbound and outbound SPSC rings as 64-segment dials with their high-water marks." },
        { title: "Before and after", text: "One dumbbell per percentile: the release before as a ring, this one as a dot." },
        { title: "Coordinated omission", text: "The same run measured closed-loop and open-loop, and how much the closed loop hides." },
      ]}
    />
  );
}
