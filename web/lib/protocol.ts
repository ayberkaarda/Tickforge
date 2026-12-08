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
  latency: LatencyStats;
  feed_seq: number;
  engine_seq: number;
  connections: number;
  md_subscribers: number;
}
