// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { NextRequest } from "next/server";
import * as route from "@/app/api/gateway/[...path]/route";

type Handler = (req: NextRequest, ctx: { params: Promise<{ path: string[] }> }) => Promise<Response>;

const calls: Array<{ url: string; init: RequestInit }> = [];

function call(method: string, path: string[], init: { headers?: Record<string, string>; body?: string; query?: string } = {}) {
  const url = `http://web.local/api/gateway/${path.map(encodeURIComponent).join("/")}${init.query ?? ""}`;
  const req = new NextRequest(url, { method, headers: init.headers, body: init.body });
  const h = (route as unknown as Record<string, Handler>)[method];
  return h(req, { params: Promise.resolve({ path }) });
}

describe("gateway proxy route", () => {
  beforeEach(() => {
    calls.length = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: URL, init: RequestInit) => {
        calls.push({ url: String(url), init });
        return new Response("{}", { status: 200, headers: { "content-type": "application/json", "set-cookie": "a=b" } });
      }),
    );
  });
  afterEach(() => vi.unstubAllGlobals());

  it("refuses paths outside the allow-list, including encoded traversal", async () => {
    for (const p of [["..", "admin"], ["orders/../admin"], ["orders", "1", "x"], ["health\n"], ["orders", "1?x=1"], ["%2e%2e"], ["orders", "-1"], ["http:", "", "evil.example"]]) {
      const r = await call("GET", p);
      expect(r.status, p.join("/")).toBe(404);
    }
    expect(calls).toHaveLength(0);
  });

  it("enforces the per-route method list", async () => {
    expect((await call("POST", ["stats"])).status).toBe(405);
    // Order endpoints are no longer proxied at all (read-only proxy): not found.
    expect((await call("GET", ["orders"])).status).toBe(404);
    expect((await call("DELETE", ["orders"])).status).toBe(405);
    expect(calls).toHaveLength(0);
  });

  it("only ever targets the configured gateway origin", async () => {
    await call("GET", ["book"], { query: "?depth=5&url=http://evil.example/" });
    expect(calls).toHaveLength(1);
    const u = new URL(calls[0].url);
    expect(u.origin).toBe("http://127.0.0.1:8080");
    expect(u.pathname).toBe("/book");
    expect(u.searchParams.get("url")).toBeNull();
    expect(u.searchParams.get("depth")).toBe("5");
  });

  it("passes the latency lab's read through, without its query", async () => {
    const r = await call("GET", ["latency"], { query: "?x=1" });
    expect(r.status).toBe(200);
    expect(calls).toHaveLength(1);
    const u = new URL(calls[0].url);
    expect(u.pathname).toBe("/latency");
    expect(u.search).toBe("");
    expect((await call("POST", ["latency"])).status).toBe(405);
    expect(calls).toHaveLength(1);
  });

  it("caps the book depth it asks the gateway for", async () => {
    await call("GET", ["book"], { query: "?depth=100000" });
    expect(new URL(calls[0].url).searchParams.get("depth")).toBe("100");
  });

  it("never forwards client headers: no credentials, cookies or forwarding headers", async () => {
    await call("GET", ["book"], {
      headers: { authorization: "Bearer t", cookie: "sid=1", "content-type": "application/json", "x-forwarded-for": "1.2.3.4", host: "evil" },
    });
    const sent = new Headers(calls[0].init.headers);
    expect([...sent.keys()]).toEqual([]);
    expect(calls[0].init.body).toBeUndefined();
  });

  it("does not pass upstream set-cookie back to the browser", async () => {
    const r = await call("GET", ["health"]);
    expect(r.headers.get("set-cookie")).toBeNull();
    expect(r.headers.get("cache-control")).toBe("no-store");
  });

  // A request body is never read or forwarded: any method that could carry one is refused.
  it("refuses requests with bodies before reading or forwarding them", async () => {
    const r = await call("POST", ["orders"], { headers: { "content-type": "application/json" }, body: "x".repeat(2 * 1024 * 1024) });
    expect(r.status).toBe(405);
    expect(calls).toHaveLength(0);
  });
});
