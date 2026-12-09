// The live headline: a market report while the book is calm, the sweep's story for
// 6.5 s after one lands. Every figure comes from the feed or /stats.

import type { BookLevel } from "./book";
import type { FeedState, Sweep } from "./feed";
import { countWord, clockFull, fmt, px, us } from "./format";
import { POUR } from "./heat";

export interface StoryInput {
  state: FeedState;
  /** Error code of a refused subscribe while the feed retries (see `MarketFeed.rejected`). */
  rejected?: string | null;
  ready: boolean;
  bids: readonly BookLevel[];
  asks: readonly BookLevel[];
  mid: number | null;
  last: number | null;
  sweep: Sweep | null;
  ownSweep: boolean;
  opsPerSec: number | null;
  p99us: number | null;
  /** What the p99 covers, e.g. "last 10 s". */
  p99span?: string | null;
  now: number;
}

export interface Story {
  kicker: string;
  tone: "report" | "story";
  hot: boolean;
  headline: string;
  deck: string;
}

const NEAR = 14;

export function restingNear(levels: readonly BookLevel[], mid: number, ticks = NEAR): number {
  let s = 0;
  for (const l of levels) {
    if (Math.abs(l.price - mid) > ticks) break;
    s += l.qty;
  }
  return s;
}

function latencyLine(i: StoryInput): string {
  if (!i.p99us) return "";
  return i.p99span ? ` Match latency p99, ${i.p99span}, is ${us(i.p99us)} µs.` : ` Match latency p99 is ${us(i.p99us)} µs.`;
}

/** What a refused subscription means, for the reader. */
function refusal(code: string): string {
  return code === "subscription_limit" ? "subscriber limit reached" : code.replace(/_/g, " ");
}

export function story(i: StoryInput): Story {
  // A book on screen is the last one received; say why no newer one comes, whatever the
  // headline, until a fresh snapshot clears the refusal (offline, then reconnecting).
  const refused = i.state !== "live" && i.rejected ? `Feed refused: ${refusal(i.rejected)}; retrying` : null;
  const sw = i.sweep;
  const age = sw ? i.now - sw.at : Infinity;
  if (sw && age < POUR.story) {
    const buy = sw.side === "buy";
    const book = buy ? "offers" : "bids";
    const who = i.ownSweep ? "Your order takes" : buy ? "Buyer lifts" : "Seller hits";
    const lastTaken = sw.fills[sw.fills.length - 1]?.price;
    const best = buy ? i.asks[0]?.price : i.bids[0]?.price;
    const refilled = best !== undefined && lastTaken !== undefined && (buy ? best <= lastTaken : best >= lastTaken);
    const tail =
      age < POUR.cool
        ? ` The ${book} near the touch are gone; makers are re-quoting.`
        : refilled
          ? ` The ${book} refilled; the new quotes start cold and warm up.`
          : ` The ${book} have not refilled yet.`;
    const lat = latencyLine(i);
    return {
      kicker: refused ?? `Pour at ${clockFull(sw.at)}`,
      tone: "story",
      hot: age < POUR.done,
      headline: `${who} ${fmt(sw.qty)} lots through ${countWord(sw.levels)} levels`,
      deck: `Average fill ${px(sw.avg)}.${lat}${tail}`,
    };
  }

  // `mid` is the view centre, so a book with one side swept empty still gets a report.
  if (!i.ready || i.mid === null) {
    const waiting =
      i.state !== "offline"
        ? "Waiting for the gateway feed"
        : i.rejected === "subscription_limit"
          ? "Gateway is at its market-data subscriber limit; retrying"
          : i.rejected
            ? `Gateway refused the feed (${i.rejected.replace(/_/g, " ")}); retrying`
            : "Gateway unreachable; retrying";
    return {
      kicker: i.ready && refused ? refused : i.state === "offline" ? "Feed offline" : "Connecting",
      tone: "report",
      hot: false,
      headline: i.ready ? "The book is empty" : waiting,
      deck: i.ready
        ? "No orders rest on either side. Place a limit order to open the book."
        : "The terminal subscribes to the gateway's conflated market data and redraws the book on every frame.",
    };
  }

  const bids = restingNear(i.bids, i.mid);
  const asks = restingNear(i.asks, i.mid);
  const lat = latencyLine(i);
  const deck = `Bids of ${fmt(bids)} lots and offers of ${fmt(asks)} lots rest within ${NEAR} ticks.${lat}`;
  const kicker = refused ?? "Market report";
  if (i.last === null) {
    return { kicker, tone: "report", hot: false, headline: `Book opens around ${px(Math.round(i.mid))}, no trades yet`, deck };
  }
  const ops = i.opsPerSec !== null ? ` with ${fmt(i.opsPerSec)} orders a second` : "";
  return { kicker, tone: "report", hot: false, headline: `Book holds at ${px(i.last)}${ops}`, deck };
}
