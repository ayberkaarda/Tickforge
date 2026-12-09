// Same-origin, read-only proxy to the gateway, so the browser needs no CORS. The terminal
// only reads /stats and the latency lab /latency (and /book, /health for checks); orders go
// over the WebSocket. Nothing
// from the client is forwarded except a capped `depth` on /book: no body, no headers.

import type { NextRequest } from "next/server";

export const dynamic = "force-dynamic";

const READABLE = new Set(["health", "stats", "latency", "book"]);
const MAX_DEPTH = 100;

function gatewayBase(): string {
  return (process.env.GATEWAY_HTTP || process.env.TICKFORGE_GATEWAY_URL || "http://127.0.0.1:8080").replace(/\/+$/, "");
}

export async function GET(req: NextRequest, ctx: { params: Promise<{ path: string[] }> }): Promise<Response> {
  const { path } = await ctx.params;
  const name = path.length === 1 ? path[0] : "";
  if (!READABLE.has(name)) return Response.json({ error: "not_found" }, { status: 404 });

  const url = new URL(`${gatewayBase()}/${name}`);
  if (name === "book") {
    const asked = Number.parseInt(req.nextUrl.searchParams.get("depth") ?? "", 10);
    url.searchParams.set("depth", String(Number.isFinite(asked) && asked > 0 ? Math.min(asked, MAX_DEPTH) : 20));
  }

  try {
    const res = await fetch(url, { method: "GET", cache: "no-store", signal: AbortSignal.timeout(5000) });
    const out = new Headers({ "cache-control": "no-store" });
    const ct = res.headers.get("content-type");
    if (ct) out.set("content-type", ct);
    return new Response(await res.arrayBuffer(), { status: res.status, headers: out });
  } catch {
    return Response.json({ error: "gateway_unreachable" }, { status: 502 });
  }
}

/** Read-only: any other method is refused before the body is read. */
function notAllowed(): Response {
  return Response.json({ error: "method_not_allowed" }, { status: 405, headers: { allow: "GET" } });
}

export const POST = notAllowed;
export const PUT = notAllowed;
export const PATCH = notAllowed;
export const DELETE = notAllowed;
