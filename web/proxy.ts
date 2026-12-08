// Per-request Content-Security-Policy for pages: scripts only from this origin or carrying
// the request's nonce (Next.js applies it to its own scripts), and WebSocket connections
// only to the gateway the terminal is configured for.

import { NextResponse, type NextRequest } from "next/server";

/** Origins the browser may open WebSockets to, mirroring the client's URL resolution. */
export function gatewayWsSources(req: NextRequest): string {
  const configured = process.env.GATEWAY_WS_URL;
  if (configured && /^wss?:\/\//.test(configured)) return new URL(configured).origin;
  if (configured && configured.startsWith("/")) {
    const host = req.headers.get("host") ?? req.nextUrl.host;
    return `ws://${host} wss://${host}`;
  }
  const hostname = req.nextUrl.hostname;
  return `ws://${hostname}:8080 wss://${hostname}:8080`;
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
    `connect-src 'self' ${gatewayWsSources(req)}`,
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
