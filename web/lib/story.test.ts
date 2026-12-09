import { describe, expect, it } from "vitest";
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
});
