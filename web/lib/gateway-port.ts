// Host port the gateway is published on, for the browser's WebSocket URL and the page CSP
// when no explicit gateway URL is configured. Compose passes its published port.

export const DEFAULT_GATEWAY_PORT = 8080;

/** A TCP port number from the environment, or the default for anything else. */
export function gatewayPort(raw: string | null | undefined): number {
  const t = (raw ?? "").trim();
  if (!/^\d{1,5}$/.test(t)) return DEFAULT_GATEWAY_PORT;
  const n = Number(t);
  return n >= 1 && n <= 65535 ? n : DEFAULT_GATEWAY_PORT;
}
