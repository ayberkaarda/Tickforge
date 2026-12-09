// Per-request Content-Security-Policy for pages: scripts only from this origin or carrying
// the request's nonce (Next.js applies it to its own scripts), and WebSocket connections
// only to the gateway the terminal is configured for.

import { NextResponse, type NextRequest } from "next/server";
import { gatewayPort } from "@/lib/gateway-port";

/**
 * The host the browser used, from the Host header. `req.nextUrl` is not it: behind the
 * standalone server it carries the bind address (0.0.0.0), not what the browser typed.
 */
export function browserHost(req: Pick<NextRequest, "headers">): { host: string; hostname: string } | null {
  const host = (req.headers.get("host") ?? "").trim();
  const m = /^(\[[0-9a-fA-F:.]+\]|[A-Za-z0-9.-]+)(?::(\d{1,5}))?$/.exec(host);
  return m ? { host, hostname: m[1] } : null;
}

/**
 * Origins the browser may open WebSockets to, mirroring the client's URL resolution: with
 * no URL configured, the gateway's published port (`GATEWAY_WS_PORT`) on the page's host.
 */
export function gatewayWsSources(
  req: Pick<NextRequest, "headers">,
  configured = process.env.GATEWAY_WS_URL,
  publishedPort = process.env.GATEWAY_WS_PORT,
): string {
  if (configured && /^wss?:\/\//.test(configured)) return new URL(configured).origin;
  const h = browserHost(req);
  // A malformed Host gets no WebSocket source rather than a wildcard.
  if (!h) return "";
  if (configured && configured.startsWith("/")) return `ws://${h.host} wss://${h.host}`;
  const port = gatewayPort(publishedPort);
  return `ws://${h.hostname}:${port} wss://${h.hostname}:${port}`;
}

export function proxy(req: NextRequest) {
  const nonce = Buffer.from(crypto.randomUUID()).toString("base64");
  const dev = process.env.NODE_ENV !== "production";
  const csp = [
    "default-src 'self'",
    `script-src 'self' 'nonce-${nonce}' 'strict-dynamic'${dev ? " 'unsafe-eval'" : ""}`,
    // React style props render as style attributes, which nonces cannot cover.
    "style-src 'self' 'unsafe-inline'",
    "img-src 'self' data:",
    "font-src 'self'",
    `connect-src 'self' ${gatewayWsSources(req)}`.trim(),
    "object-src 'none'",
    "base-uri 'self'",
    "form-action 'self'",
    "frame-ancestors 'none'",
  ].join("; ");

  const headers = new Headers(req.headers);
  headers.set("x-nonce", nonce);
  headers.set("Content-Security-Policy", csp);
  const res = NextResponse.next({ request: { headers } });
  res.headers.set("Content-Security-Policy", csp);
  return res;
}

export const config = {
  matcher: [
    {
      source: "/((?!api|_next/static|_next/image|favicon.ico).*)",
      missing: [
        { type: "header", key: "next-router-prefetch" },
        { type: "header", key: "purpose", value: "prefetch" },
      ],
    },
  ],
};
