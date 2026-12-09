// Long-lived clients behind the terminal: market data, the order session and /stats.

import { MarketFeed } from "@/lib/feed";
import { OrderSession } from "@/lib/session";
import { StatsPoller } from "@/lib/stats";
import { DEFAULT_GATEWAY_PORT } from "@/lib/gateway-port";

export interface Runtime {
  feed: MarketFeed;
  session: OrderSession;
  stats: StatsPoller;
}

/**
 * Gateway WebSocket URL. An absolute ws(s) URL is used as is; a path is resolved against
 * the page's host; with nothing configured the gateway is assumed on its published port
 * (8080 unless the deployment says otherwise) of the host that served the page.
 */
export function resolveWsUrl(configured: string | null, port = DEFAULT_GATEWAY_PORT): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  if (configured) {
    if (/^wss?:\/\//.test(configured)) return configured;
    if (configured.startsWith("/")) return `${proto}//${window.location.host}${configured}`;
    return configured;
  }
  return `${proto}//${window.location.hostname}:${port}/ws`;
}

export function createRuntime(configured: string | null, port = DEFAULT_GATEWAY_PORT): Runtime {
  const url = () => resolveWsUrl(configured, port);
  return {
    feed: new MarketFeed({ url, conflateMs: 50 }),
    session: new OrderSession({ url }),
    stats: new StatsPoller("/api/gateway/stats", 1000),
  };
}

export interface PerfProbe {
  /** rAF frame intervals (ms), newest last. */
  frames: number[];
  /** Time spent drawing each frame (ms). */
  draws: number[];
  /** When true, each frame also leaves a `tf-frame` performance mark and a `tf-draw` measure. */
  marks: boolean;
  reset(): void;
}

declare global {
  interface Window {
    __tfPerf?: PerfProbe;
  }
}

const KEEP = 1200;

export function perfProbe(): PerfProbe {
  if (window.__tfPerf) return window.__tfPerf;
  const p: PerfProbe = {
    frames: [],
    draws: [],
    marks: false,
    reset() {
      p.frames.length = 0;
      p.draws.length = 0;
      if (typeof performance.clearMarks === "function") performance.clearMarks("tf-frame");
      if (typeof performance.clearMeasures === "function") performance.clearMeasures("tf-draw");
    },
  };
  window.__tfPerf = p;
  return p;
}

export function recordFrame(p: PerfProbe, interval: number, drawStart: number, drawEnd: number): void {
  p.frames.push(interval);
  p.draws.push(drawEnd - drawStart);
  if (p.frames.length > KEEP) p.frames.splice(0, p.frames.length - KEEP);
  if (p.draws.length > KEEP) p.draws.splice(0, p.draws.length - KEEP);
  if (p.marks) {
    performance.mark("tf-frame", { startTime: drawStart });
    performance.measure("tf-draw", { start: drawStart, end: drawEnd });
  }
}
