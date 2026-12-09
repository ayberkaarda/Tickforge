import { describe, expect, it } from "vitest";
import { clockFull } from "./format";
import { story, type StoryInput } from "./story";

const base: StoryInput = { state: "offline", ready: false, bids: [], asks: [], mid: null, last: null, sweep: null, ownSweep: false, opsPerSec: null, p99us: null, now: 0 };

describe("story while the feed is down", () => {
  it("says why when the gateway refuses the subscription", () => {
    expect(story(base).headline).toBe("Gateway unreachable; retrying");
    expect(story({ ...base, rejected: "subscription_limit" }).headline).toBe("Gateway is at its market-data subscriber limit; retrying");
    expect(story({ ...base, rejected: "rate_limited" }).headline).toBe("Gateway refused the feed (rate limited); retrying");
  });

  it("says why the feed stopped even with a book already on screen", () => {
    const shown: StoryInput = { ...base, ready: true, bids: [{ price: 99, qty: 4, changedAt: 0, bornAt: 0 }], asks: [{ price: 101, qty: 3, changedAt: 0, bornAt: 0 }], mid: 100, rejected: "subscription_limit" };
    expect(story(shown).kicker).toBe("Feed refused: subscriber limit reached; retrying");
    expect(story({ ...shown, rejected: null }).kicker).toBe("Market report");
  });

  it("story keeps the refusal reason while a sweep headline shows", () => {
    const sweep = { id: 1, side: "buy" as const, engineSeq: 9, qty: 7, levels: 2, avg: 101.5, fills: [{ price: 101, qty: 3, q0: 3 }, { price: 102, qty: 4, q0: 4 }], at: 1_000 };
    const shown: StoryInput = { ...base, ready: true, bids: [{ price: 99, qty: 4, changedAt: 0, bornAt: 0 }], asks: [{ price: 103, qty: 3, changedAt: 0, bornAt: 0 }], mid: 101, sweep, now: 2_000, rejected: "subscription_limit" };
    const s = story(shown);
    expect(s.headline).toBe("Buyer lifts 7 lots through two levels");
    expect(s.kicker).toBe("Feed refused: subscriber limit reached; retrying");
    expect(story({ ...shown, rejected: null }).kicker).toBe("Pour at " + clockFull(1_000));
    // Reconnecting after the refusal: no fresh snapshot yet, so the reason still holds.
    expect(story({ ...shown, state: "connecting" }).kicker).toBe("Feed refused: subscriber limit reached; retrying");
  });

  it("story keeps the refusal reason on an empty loaded book", () => {
    const empty: StoryInput = { ...base, ready: true, rejected: "rate_limited" };
    const s = story(empty);
    expect(s.headline).toBe("The book is empty");
    expect(s.kicker).toBe("Feed refused: rate limited; retrying");
    expect(story({ ...empty, rejected: null }).kicker).toBe("Feed offline");
    expect(story({ ...empty, state: "connecting" }).kicker).toBe("Feed refused: rate limited; retrying");
  });
});
