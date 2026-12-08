// Shared setup for the end-to-end specs: make sure the market is moving. With the demo
// bots running the gateway is already busy; otherwise start the local activity driver.

import { ordersPerSec, startActivity, type Activity } from "./activity";

export const GATEWAY_URL = (process.env.GATEWAY_URL ?? "http://localhost:8080").replace(/\/+$/, "");
export const GATEWAY_WS = process.env.GATEWAY_WS ?? `${GATEWAY_URL.replace(/^http/, "ws")}/ws`;

export async function ensureActivity(): Promise<{ activity: Activity | null; bots: boolean }> {
  // Give the bots a few seconds to connect before deciding they are absent.
  for (let i = 0; i < 5; i++) {
    if ((await ordersPerSec(GATEWAY_URL)) >= 5) return { activity: null, bots: true };
    await new Promise((r) => setTimeout(r, 1000));
  }
  const activity = await startActivity({ wsUrl: GATEWAY_WS, sweepEveryMs: 4000, firstSweepMs: 2500 });
  await new Promise((r) => setTimeout(r, 1500));
  return { activity, bots: false };
}

export function p(values: number[], q: number): number {
  if (!values.length) return NaN;
  const s = [...values].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.floor(q * s.length))];
}
