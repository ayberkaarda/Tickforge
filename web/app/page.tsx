import { connection } from "next/server";
import { Terminal } from "@/components/terminal/Terminal";

export default async function TerminalPage() {
  // Read at request time so one image serves any deployment.
  await connection();
  const wsUrl = process.env.GATEWAY_WS_URL || null;
  return <Terminal wsUrl={wsUrl} />;
}
