// @vitest-environment node
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { browserHost, gatewayWsSources } from "@/proxy";

const req = (host?: string) => ({ headers: new Headers(host === undefined ? {} : { host }) });

describe("page CSP connect-src", () => {
  // The defaults must not depend on the environment the tests run in.
  const keys = ["GATEWAY_WS_URL", "GATEWAY_WS_PORT"] as const;
  const saved = keys.map((k) => process.env[k]);
  beforeEach(() => {
    for (const k of keys) delete process.env[k];
  });
  afterEach(() => {
    keys.forEach((k, i) => {
      if (saved[i] === undefined) delete process.env[k];
      else process.env[k] = saved[i];
    });
  });

  it("allows the gateway on port 8080 of the host the browser used, not the bind address", () => {
    expect(gatewayWsSources(req("localhost:3000"), "")).toBe("ws://localhost:8080 wss://localhost:8080");
    expect(gatewayWsSources(req("10.0.0.5:3000"), undefined)).toBe("ws://10.0.0.5:8080 wss://10.0.0.5:8080");
    expect(gatewayWsSources(req("[::1]:3000"), "")).toBe("ws://[::1]:8080 wss://[::1]:8080");
  });

  it("follows the published gateway port when no URL is configured", () => {
    expect(gatewayWsSources(req("localhost:3001"), "", "18080")).toBe("ws://localhost:18080 wss://localhost:18080");
    // Anything that is not a port falls back to the default rather than widening the policy.
    expect(gatewayWsSources(req("localhost:3001"), "", "8080 *")).toBe("ws://localhost:8080 wss://localhost:8080");
    expect(gatewayWsSources(req("localhost:3001"), "", "70000")).toBe("ws://localhost:8080 wss://localhost:8080");
  });

  it("uses a configured absolute URL as is, and a path against the page host", () => {
    expect(gatewayWsSources(req("localhost:3000"), "wss://gw.example:9443/ws")).toBe("wss://gw.example:9443");
    expect(gatewayWsSources(req("terminal.example"), "/ws")).toBe("ws://terminal.example wss://terminal.example");
  });

  it("gives no WebSocket source for a missing or malformed Host", () => {
    expect(gatewayWsSources(req(), "")).toBe("");
    expect(gatewayWsSources(req("evil.example:80 *"), "")).toBe("");
    expect(browserHost(req("a.b;c"))).toBeNull();
  });
});
