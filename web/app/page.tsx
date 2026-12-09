import { connection } from "next/server";
import { Terminal } from "@/components/terminal/Terminal";
import { gatewayPort } from "@/lib/gateway-port";

export default async function TerminalPage() {
  // Read at request time so one image serves any deployment.
  await connection();
  const wsUrl = process.env.GATEWAY_WS_URL || null;
  const wsPort = gatewayPort(process.env.GATEWAY_WS_PORT);
  return <Terminal wsUrl={wsUrl} wsPort={wsPort} />;
}
