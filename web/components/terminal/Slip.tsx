"use client";

import { Glyph } from "@/components/Glyph";
import { useState } from "react";
import type { OrderBook } from "@/lib/book";
import type { Side } from "@/lib/protocol";
import type { Execution, OrderType, OwnOrder } from "@/lib/session";
import { age, fmt, parsePx, parseQty, px, rtt } from "@/lib/format";
import type { Runtime } from "./runtime";

interface Estimate {
  avg: string;
  levels: string;
  slip: string;
  crosses: boolean;
}

/** Walk the other side of the book to price the order before it is sent. */
export function estimate(book: OrderBook, side: Side, type: OrderType, limit: number | null, qty: number | null): Estimate {
  const none = { avg: "—", levels: "—", slip: "—", crosses: false };
  if (!qty) return none;
  const levels = book.levels(side === "buy" ? "sell" : "buy");
  if (!levels.length) return type === "market" ? { avg: "no liquidity", levels: "0", slip: "—", crosses: false } : { avg: "rests on book", levels: "0", slip: "0.000", crosses: false };
  if (type === "limit" && limit === null) return none;
  let left = qty;
  let sum = 0;
  let n = 0;
  let lv = 0;
  for (const l of levels) {
    if (left <= 0) break;
    if (type === "limit" && limit !== null && (side === "buy" ? l.price > limit : l.price < limit)) break;
    const x = Math.min(left, l.qty);
    sum += x * l.price;
    n += x;
    left -= x;
    lv++;
  }
  if (!n) return { avg: "rests on book", levels: "0", slip: "0.000", crosses: false };
  const avg = sum / n;
  return { avg: px(avg), levels: String(lv), slip: (Math.abs(avg - levels[0].price) * 0.01).toFixed(3), crosses: true };
}

function execText(e: Execution): string {
  const at = e.price !== null ? px(e.price) : "";
  switch (e.kind) {
    case "ack":
      return e.price === null ? `#${e.orderId} ${fmt(e.qty)} at market` : `#${e.orderId} ${fmt(e.qty)} @ ${at} placed`;
    case "partial_fill":
    case "fill":
      return e.levels > 1 ? `${fmt(e.qty)} @ ${at} ${e.levels} lvls` : `${fmt(e.qty)} @ ${at} ${e.kind === "fill" ? "filled" : "partial"}`;
    case "cancelled":
      return `#${e.orderId} cancelled${e.qty ? ` ${fmt(e.qty)}` : ""}${e.reason === "no_liquidity" ? ", no liquidity" : ""}`;
    case "amended":
      return `#${e.orderId} now ${fmt(e.qty)} @ ${at}`;
    case "rejected":
      return `rejected: ${(e.reason ?? "unknown").replace(/_/g, " ")}`;
    default:
      return e.reason ?? "";
  }
}

const SESSION_LABEL = { idle: "Idle", connecting: "Connecting", live: "Session open", offline: "Offline, retrying" } as const;

function CrossIcon() {
  return (
    <svg width="9" height="9" viewBox="0 0 10 10" aria-hidden="true">
      <path d="M2 2l6 6M8 2 2 8" stroke="#e8e2d8" strokeWidth="1.4" />
    </svg>
  );
}

function AmendIcon() {
  return (
    <svg width="11" height="11" viewBox="0 0 12 12" aria-hidden="true">
      <path d="M2 10h2.2L10 4.2 7.8 2 2 7.8Z" fill="none" stroke="#e8e2d8" strokeWidth="1.2" />
    </svg>
  );
}

/** Order slip, the owner's resting orders and their executions. */
export function Slip({ rt, now }: { rt: Runtime; now: number }) {
  const { feed, session } = rt;
  const book = feed.book;
  const [side, setSide] = useState<Side>("buy");
  const [type, setType] = useState<OrderType>("limit");
  /** null = follow the market (four ticks away from the touch, so it rests). */
  const [priceText, setPriceText] = useState<string | null>(null);
  const [qtyText, setQtyText] = useState("10");
  const [editing, setEditing] = useState<number | null>(null);

  const editOrder: OwnOrder | undefined = editing !== null ? session.orders.get(editing) : undefined;
  // The form stays an amend form until the user leaves it, even when the order is gone
  // (filled or cancelled meanwhile): submitting it must never send a new order instead.
  const amend = editing !== null;
  const gone = amend && !editOrder;
  const effSide = editOrder ? editOrder.side : side;
  const effType: OrderType = amend ? "limit" : type;

  const bb = book.bestBid();
  const ba = book.bestAsk();
  const suggested = effSide === "buy" ? (bb !== null ? bb - 4 : ba !== null ? ba - 5 : null) : ba !== null ? ba + 4 : bb !== null ? bb + 5 : null;
  const shownPrice = priceText ?? (suggested !== null && suggested > 0 ? px(suggested) : "");
  const limit = effType === "limit" ? parsePx(shownPrice) : null;
  const qty = parseQty(qtyText);
  const est = estimate(book, effSide, effType, limit, qty);
  const live = session.state === "live";
  const valid = !gone && !!qty && (effType === "market" || limit !== null);

  let hint = "";
  let warn = false;
  if (gone) {
    hint = `Order #${editing} is no longer open (filled or cancelled). Go back to a new order.`;
    warn = true;
  } else if (!live) {
    hint = session.state === "offline" ? "Order session offline; retrying." : "Opening the order session…";
    warn = true;
  } else if (!qty) {
    hint = qtyText.trim() === "" ? "Enter a quantity in lots." : "Quantity is a whole number of lots.";
    warn = true;
  } else if (effType === "limit" && limit === null) {
    hint = shownPrice.trim() === "" ? "Enter a limit price." : "Price takes at most two decimals, above zero.";
    warn = true;
  } else if (editOrder) {
    hint = `Amending #${editOrder.orderId}: new open size and price.`;
  } else if (effType === "limit" && limit !== null && qty) {
    hint = est.crosses ? "Crosses the spread and fills now." : "Rests on the book.";
  } else if (effType === "market" && qty) {
    hint = "Takes liquidity now; no remainder rests.";
  }

  const label = gone
    ? `Order #${editing} closed`
    : editOrder
      ? `Amend #${editOrder.orderId} to ${qty ? fmt(qty) : "…"}${limit !== null ? ` @ ${px(limit)}` : ""}`
      : `${effSide === "buy" ? "Buy" : "Sell"} ${qty ? fmt(qty) : ""}${effType === "market" ? " at market" : limit !== null ? ` limit ${px(limit)}` : " limit"}`;

  const submit = () => {
    if (!live || !valid || !qty) return;
    if (amend) {
      if (!editOrder) return;
      session.amend(editOrder.orderId, limit !== editOrder.price ? limit : null, qty);
      setEditing(null);
      setPriceText(null);
      return;
    }
    session.place({ side: effSide, type: effType, price: limit ?? undefined, qty });
  };

  const startAmend = (o: OwnOrder) => {
    setEditing(o.orderId);
    setPriceText(px(o.price));
    setQtyText(String(o.leaves));
  };

  const stopAmend = () => {
    setEditing(null);
    setPriceText(null);
  };

  const open = session.openOrders();
  const execs = session.executions.slice(0, 4);

  return (
    <div className="tf-col tf-rule" aria-label="Order slip and your orders">
      <div className="tf-panel-head">
        <h2 className="tf-h">{amend ? "Amend order" : "Order slip"}</h2>
        <span className="tf-ash" style={{ marginLeft: "auto" }} data-testid="session-state">
          {SESSION_LABEL[session.state]}
        </span>
      </div>
      <form
        className="tf-slip"
        onSubmit={(e) => {
          e.preventDefault();
          submit();
        }}
      >
        <div className="tf-seg" role="group" aria-label="Side">
          <button type="button" aria-pressed={effSide === "buy"} disabled={amend} onClick={() => setSide("buy")}>
            Buy
          </button>
          <button type="button" aria-pressed={effSide === "sell"} disabled={amend} onClick={() => setSide("sell")}>
            Sell
          </button>
        </div>
        <div className="tf-types" role="group" aria-label="Order type">
          {amend ? (
            <button type="button" className="tf-linkbtn" onClick={stopAmend} style={{ borderBottom: 0 }}>
              Back to a new order
            </button>
          ) : (
            <>
              <button type="button" aria-pressed={type === "limit"} onClick={() => setType("limit")}>
                Limit
              </button>
              <button type="button" aria-pressed={type === "market"} onClick={() => setType("market")}>
                Market
              </button>
            </>
          )}
        </div>
        <div className="tf-fields">
          <label>
            Price
            <input
              name="price"
              type="text"
              inputMode="decimal"
              autoComplete="off"
              value={effType === "market" ? "Market" : shownPrice}
              disabled={effType === "market"}
              aria-invalid={effType === "limit" && limit === null}
              onChange={(e) => setPriceText(e.target.value)}
              // Touching the field pins the price shown: otherwise entering the very value it
              // follows fires no change and the price keeps moving with the market.
              onFocus={() => setPriceText((t) => t ?? shownPrice)}
            />
          </label>
          <label>
            Quantity
            <input
              name="qty"
              type="text"
              inputMode="numeric"
              autoComplete="off"
              value={qtyText}
              aria-invalid={!qty}
              onChange={(e) => setQtyText(e.target.value)}
            />
          </label>
        </div>
        <div className="tf-est">
          <span>Est. avg price</span>
          <span>{est.avg}</span>
          <span>Levels crossed</span>
          <span>{est.levels}</span>
          <span>Slippage</span>
          <span>{est.slip}</span>
        </div>
        <button type="submit" className="tf-submit" disabled={!live || !valid}>
          {label}
        </button>
        <div className="tf-hint" data-tone={warn ? "warn" : undefined} role="status">
          {hint}
        </div>
      </form>

      <div className="tf-own-head">
        <h2 className="tf-h">Your orders</h2>
        <span style={{ marginLeft: 8, color: "var(--tf-straw)" }} data-testid="own-count">
          {open.length}
        </span>
        <span className="tf-ash" style={{ marginLeft: 6 }}>
          resting
        </span>
      </div>
      <div className="tf-colhead tf-own-grid">
        <span>Side</span>
        <span>Price</span>
        <span>Filled</span>
        <span>Age</span>
        <span />
        <span />
      </div>
      <div className="tf-own-list" data-testid="own-orders">
        {open.map((o) => (
          <div key={o.orderId} className={`tf-own-row tf-own-grid${editing === o.orderId ? " is-editing" : ""}`} data-order-id={o.orderId}>
            <span>{o.side === "buy" ? "Buy" : "Sell"}</span>
            <span>{px(o.price)}</span>
            <span className="tf-bone">
              {fmt(o.filled)}/{fmt(o.qty)}
            </span>
            <span className="tf-ash">{age(now - o.bornAt)}</span>
            <button type="button" className="tf-icon-btn" aria-label={`Amend order ${o.orderId}`} onClick={() => startAmend(o)}>
              <AmendIcon />
            </button>
            <button
              type="button"
              className="tf-icon-btn"
              aria-label={`Cancel order ${o.orderId}`}
              onClick={() => {
                if (editing === o.orderId) stopAmend();
                session.cancel(o.orderId);
              }}
            >
              <CrossIcon />
            </button>
          </div>
        ))}
        {open.length === 0 ? <div className="tf-empty">Nothing resting. A limit order away from the touch rests here.</div> : null}
      </div>

      <div className="tf-execs">
        <div className="tf-label">Executions</div>
        <div data-testid="executions">
          {execs.map((e) => (
            <div key={e.id} className={`tf-exec${e.kind === "rejected" ? " is-reject" : ""}`}>
              <span>{e.side ? <Glyph kind={e.side === "buy" ? "up" : "down"} label={e.side === "buy" ? "Buy" : "Sell"} /> : "·"}</span>
              <span>{execText(e)}</span>
              <span>{e.rttMs !== null ? rtt(e.rttMs) : ""}</span>
            </div>
          ))}
          {execs.length === 0 ? <div className="tf-ash">None yet this session.</div> : null}
        </div>
      </div>
    </div>
  );
}
