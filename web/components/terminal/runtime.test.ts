import { describe, expect, it } from "vitest";
import { resolveWsUrl } from "./runtime";

describe("gateway WebSocket URL", () => {
  it("defaults to the published gateway port on the page's host", () => {
    const host = window.location.hostname;
    expect(resolveWsUrl(null)).toBe(`ws://${host}:8080/ws`);
    expect(resolveWsUrl(null, 18080)).toBe(`ws://${host}:18080/ws`);
  });

  it("uses a configured URL whatever the port", () => {
    expect(resolveWsUrl("wss://gw.example/ws", 18080)).toBe("wss://gw.example/ws");
    expect(resolveWsUrl("/ws", 18080)).toBe(`ws://${window.location.host}/ws`);
  });
});
