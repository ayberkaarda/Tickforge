import type { Metadata } from "next";
import { connection } from "next/server";
import { LaterPage } from "@/components/LaterPage";

export const metadata: Metadata = { title: "Engine · Tickforge" };

export default async function EnginePage() {
  await connection();
  return (
    <LaterPage
      current="engine"
      kicker="Engine and benchmarks"
      headline="The engine report opens with the benchmark suite"
      deck="It will set each optimisation against its baseline on the same scenarios and the same machine, and show the determinism check that replays every run to an identical hash."
      plan={[
        { title: "Architecture", text: "Gateway, inbound ring, sequencer, matching, outbound ring and market data, with thread zones and hop medians." },
        { title: "Where the median goes", text: "One stacked bar splitting the median order's time across the stations." },
        { title: "Benchmark grid", text: "Scenarios by baseline and optimised engine: orders a second, p50, p99, p99.9 and the gain." },
        { title: "Determinism proof", text: "Event, trade and log counts with the replay hash, run three times." },
        { title: "What changed in the book", text: "The data structures before and after, and what each change bought." },
        { title: "Machine", text: "CPU, memory, kernel and compiler the figures were taken on." },
      ]}
    />
  );
}
