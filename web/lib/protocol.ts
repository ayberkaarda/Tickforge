// Wire types of the gateway's JSON WebSocket (`/ws`) and REST API.
// See docs/PROTOCOL.md. Prices are integer ticks, quantities integer lots.

export type Side = "buy" | "sell";

export interface Level {
  price: number;
  qty: number;
}

export interface SnapshotMsg {
  type: "snapshot";
  seq: number;
  engine_seq: number;
  bids: Level[];
  asks: Level[];
}

export interface DeltaMsg {
  type: "delta";
  seq: number;
  engine_seq: number;
  side: Side;
  price: number;
  qty: number;
}

export interface TradeMsg {
  type?: "trade";
  seq: number;
  engine_seq: number;
  price: number;
  qty: number;
  aggressor: Side;
}

export interface LevelUpdate {
  side: Side;
  price: number;
  qty: number;
}

export interface ConflatedMsg {
  type: "conflated";
  from_seq: number;
  seq: number;
  engine_seq: number;
  levels: LevelUpdate[];
  trades: TradeMsg[];
  trades_omitted: number;
}

export type ReportKind = "ack" | "partial_fill" | "fill" | "cancelled" | "rejected" | "amended";

export interface ExecReport {
  type: "exec_report";
  kind: ReportKind;
  order_id: number | null;
  client_order_id: number;
  side: Side;
  price: number | null;
  last_qty: number;
  leaves_qty: number;
  reason: string | null;
  engine_seq: number;
}

export interface ErrorMsg {
  type: "error";
  code: string;
  message: string;
}

export type ServerMsg =
  | SnapshotMsg
  | DeltaMsg
  | (TradeMsg & { type: "trade" })
  | ConflatedMsg
  | ExecReport
  | ErrorMsg
  | { type: "unsubscribed" }
  | { type: "pong" };

export interface LatencyStats {
  count: number;
  p50_us: number;
  p99_us: number;
  p999_us: number;
  max_us: number;
}

export interface StatsResponse {
  commands_total: number;
  orders_per_sec: number;
  /** Every command since the gateway started. */
  latency: LatencyStats;
  /** The last completed rolling window only (count 0 when it was idle); absent on older gateways. */
  latency_window?: LatencyStats;
  /** Length of that window in seconds. */
  latency_window_s?: number;
  feed_seq: number;
  engine_seq: number;
  connections: number;
  md_subscribers: number;
}

// ---- GET /latency (docs/PROTOCOL.md, "`GET /latency`") ----------------------------

/** Samples with `lo_us <= latency < hi_us`; bucket `index` spans 2^(index/5) to 2^((index+1)/5) ns. */
export interface LatencyBucket {
  index: number;
  lo_us: number;
  hi_us: number;
  count: number;
}

/** One rank of the percentile ladder. */
export interface LatencyRank {
  /** "p50", "p90", "p99", "p99.9", "p99.99" or "max". */
  label: string;
  /** 0 to 1 (1 for max). */
  quantile: number;
  us: number;
  /** Samples slower than `us`. */
  slower: number;
}

export interface LatencyHistogram {
  count: number;
  min_us: number;
  mean_us: number;
  /** Non-empty buckets only, in increasing latency order. */
  buckets: LatencyBucket[];
  /** Empty when `count` is 0. */
  ladder: LatencyRank[];
}

/** Percentiles of one second. */
export interface LatencyPoint {
  /** End of the second, ms since the Unix epoch. */
  t_ms: number;
  count: number;
  p50_us: number;
  p99_us: number;
  p999_us: number;
  max_us: number;
}

export interface RingOccupancy {
  capacity: number;
  /** Highest occupancy over the last whole second. */
  peak_1s: number;
  /** Highest occupancy since the gateway started. */
  high_water: number;
}

/** Body of `GET /latency`: the latency lab's live data, same t0 to t1 service time as /stats. */
export interface LatencyLab {
  buckets_per_octave: number;
  /** Length of `window` in seconds. */
  window_s: number;
  /** The most recent completed window. */
  window: LatencyHistogram;
  /**
   * Number of `window` since the gateway started; the next window is one more, a bigger
   * step means windows were skipped. Absent from older gateways.
   */
  window_index?: number;
  /** When the gateway process started (ms since the Unix epoch); window numbers compare only within one. */
  started_ms?: number;
  /** Every command since the gateway started. */
  cumulative: LatencyHistogram;
  /** One point per second, oldest first, at most 120. */
  series: LatencyPoint[];
  rings: { inbound: RingOccupancy; outbound: RingOccupancy };
  orders_per_sec: number;
}
