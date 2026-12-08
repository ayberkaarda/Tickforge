// L2 order book mirror that follows the gateway feed rules (docs/PROTOCOL.md, section 4):
// load a snapshot, then apply contiguous deltas or conflated batches; any hole in the
// feed sequence is a gap, and the client must ask for a new snapshot.

import type { ConflatedMsg, DeltaMsg, Level, Side, SnapshotMsg } from "./protocol";

export interface LevelState {
  qty: number;
  /** Wall time (ms) of the last quantity change; 0 when loaded from a snapshot. */
  changedAt: number;
  /** Wall time (ms) the level appeared on the feed; 0 when loaded from a snapshot. */
  bornAt: number;
}

export interface BookLevel extends LevelState {
  price: number;
}

/**
 * A level that reappears within this long of being removed is the same quote re-placed
 * (makers cancel and replace all the time), not a new level, so it keeps its warmth.
 */
export const REQUOTE_MS = 1500;

/** Outcome of applying one feed message. */
export type ApplyResult = "applied" | "stale" | "gap" | "no-snapshot";

export class OrderBook {
  private readonly bids = new Map<number, LevelState>();
  private readonly asks = new Map<number, LevelState>();
  private sortedBids: BookLevel[] | null = null;
  private sortedAsks: BookLevel[] | null = null;
  private readonly removedAt = new Map<string, number>();
  /** Last feed sequence number reflected in the book; null before the first snapshot. */
  seq: number | null = null;
  engineSeq = 0;
  /** Increases on every change, so renderers can skip unchanged frames. */
  version = 0;

  get ready(): boolean {
    return this.seq !== null;
  }

  /** Forget everything; the next message must be a snapshot. */
  reset(): void {
    this.bids.clear();
    this.asks.clear();
    this.seq = null;
    this.touch();
  }

  applySnapshot(msg: Pick<SnapshotMsg, "seq" | "engine_seq" | "bids" | "asks">): void {
    this.bids.clear();
    this.asks.clear();
    for (const l of msg.bids) if (l.qty > 0) this.bids.set(l.price, { qty: l.qty, changedAt: 0, bornAt: 0 });
    for (const l of msg.asks) if (l.qty > 0) this.asks.set(l.price, { qty: l.qty, changedAt: 0, bornAt: 0 });
    this.seq = msg.seq;
    this.engineSeq = msg.engine_seq;
    this.touch();
  }

  /** Classify a feed message that covers `fromSeq..=toSeq` against the current book. */
  check(fromSeq: number, toSeq: number): ApplyResult {
    if (this.seq === null) return "no-snapshot";
    if (toSeq <= this.seq) return "stale";
    if (fromSeq !== this.seq + 1) return "gap";
    return "applied";
  }

  applyDelta(msg: Pick<DeltaMsg, "seq" | "engine_seq" | "side" | "price" | "qty">, now = Date.now()): ApplyResult {
    const r = this.check(msg.seq, msg.seq);
    if (r !== "applied") return r;
    this.setLevel(msg.side, msg.price, msg.qty, now);
    this.seq = msg.seq;
    this.engineSeq = msg.engine_seq;
    this.touch();
    return r;
  }

  /** A raw trade print only advances the sequence; the level change arrives as a delta. */
  applyTrade(msg: { seq: number; engine_seq: number }): ApplyResult {
    const r = this.check(msg.seq, msg.seq);
    if (r !== "applied") return r;
    this.seq = msg.seq;
    this.engineSeq = msg.engine_seq;
    return r;
  }

  applyConflated(msg: Pick<ConflatedMsg, "from_seq" | "seq" | "engine_seq" | "levels">, now = Date.now()): ApplyResult {
    const r = this.check(msg.from_seq, msg.seq);
    if (r !== "applied") return r;
    for (const l of msg.levels) this.setLevel(l.side, l.price, l.qty, now);
    this.seq = msg.seq;
    this.engineSeq = msg.engine_seq;
    this.touch();
    return r;
  }

  /** Mark a level as newly placed (cold), e.g. a refill of a level a sweep took. */
  markBorn(side: Side, price: number, now: number): void {
    const l = (side === "buy" ? this.bids : this.asks).get(price);
    if (l) {
      l.bornAt = now;
      this.touch();
    }
  }

  qtyAt(side: Side, price: number): number {
    return (side === "buy" ? this.bids : this.asks).get(price)?.qty ?? 0;
  }

  /** Levels best first: bids highest first, asks lowest first. */
  levels(side: Side): readonly BookLevel[] {
    if (side === "buy") {
      if (!this.sortedBids) this.sortedBids = sortLevels(this.bids, -1);
      return this.sortedBids;
    }
    if (!this.sortedAsks) this.sortedAsks = sortLevels(this.asks, 1);
    return this.sortedAsks;
  }

  bestBid(): number | null {
    return this.levels("buy")[0]?.price ?? null;
  }

  bestAsk(): number | null {
    return this.levels("sell")[0]?.price ?? null;
  }

  /** Plain copy of the top `depth` levels per side, for tests and debugging. */
  toSnapshot(depth = Infinity): { bids: Level[]; asks: Level[] } {
    const pick = (ls: readonly BookLevel[]) => ls.slice(0, depth).map((l) => ({ price: l.price, qty: l.qty }));
    return { bids: pick(this.levels("buy")), asks: pick(this.levels("sell")) };
  }

  private setLevel(side: Side, price: number, qty: number, now: number): void {
    const map = side === "buy" ? this.bids : this.asks;
    const cur = map.get(price);
    if (qty <= 0) {
      if (cur) {
        map.delete(price);
        this.removedAt.set(`${side}:${price}`, now);
        if (this.removedAt.size > 4096) for (const [k, t] of this.removedAt) if (now - t > REQUOTE_MS) this.removedAt.delete(k);
      }
    } else if (cur) {
      if (cur.qty !== qty) {
        cur.qty = qty;
        cur.changedAt = now;
      }
    } else {
      const gone = this.removedAt.get(`${side}:${price}`);
      const requote = gone !== undefined && now - gone < REQUOTE_MS;
      map.set(price, { qty, changedAt: now, bornAt: requote ? 0 : now });
    }
  }

  private touch(): void {
    this.sortedBids = null;
    this.sortedAsks = null;
    this.version++;
  }
}

function sortLevels(map: Map<number, LevelState>, dir: 1 | -1): BookLevel[] {
  const out: BookLevel[] = [];
  for (const [price, s] of map) out.push({ price, qty: s.qty, changedAt: s.changedAt, bornAt: s.bornAt });
  out.sort((a, b) => (a.price - b.price) * dir);
  return out;
}
