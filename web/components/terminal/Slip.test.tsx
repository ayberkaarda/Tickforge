import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { MarketFeed } from "@/lib/feed";
import { OrderSession } from "@/lib/session";
import { StatsPoller } from "@/lib/stats";
import { FakeSocket } from "@/test/fake-socket";
import { estimate, Slip } from "./Slip";
import type { Runtime } from "./runtime";

function runtime(): { rt: Runtime; md: FakeSocket; os: FakeSocket } {
  FakeSocket.all = [];
  const feed = new MarketFeed({ url: "ws://gw/ws", socketFactory: FakeSocket.factory });
  const session = new OrderSession({ url: "ws://gw/ws", socketFactory: FakeSocket.factory });
  feed.start();
  const md = FakeSocket.last();
  session.start();
  const os = FakeSocket.last();
  md.open();
  os.open();
  md.push({
    type: "snapshot",
    seq: 1,
    engine_seq: 1,
    bids: [
      { price: 10_000, qty: 20 },
      { price: 9_999, qty: 30 },
    ],
    asks: [
      { price: 10_002, qty: 10 },
      { price: 10_003, qty: 15 },
    ],
  });
  return { rt: { feed, session, stats: new StatsPoller() }, md, os };
}

afterEach(cleanup);

describe("estimate", () => {
  it("walks the other side of the book", () => {
    const { rt } = runtime();
    const e = estimate(rt.feed.book, "buy", "market", null, 20);
    expect(e).toMatchObject({ levels: "2", crosses: true, avg: (((10_002 * 10 + 10_003 * 10) / 20) * 0.01).toFixed(2) });
    expect(estimate(rt.feed.book, "buy", "limit", 10_001, 5)).toMatchObject({ avg: "rests on book", crosses: false });
    expect(estimate(rt.feed.book, "sell", "limit", 10_000, 25)).toMatchObject({ levels: "1", crosses: true });
  });
});

describe("Slip", () => {
  it("places a limit order resting four ticks behind the touch by default", () => {
    const { rt, os } = runtime();
    render(<Slip rt={rt} now={0} />);
    const submit = screen.getByRole("button", { name: /buy 10 limit 99\.96/i });
    fireEvent.click(submit);
    expect(os.sent).toEqual([{ type: "new_order", client_order_id: 1, side: "buy", order_type: "limit", qty: 10, price: 9_996 }]);
  });

  it("stops following the market once the price field is touched", () => {
    const { rt, md } = runtime();
    const { rerender } = render(<Slip rt={rt} now={0} />);
    fireEvent.focus(screen.getByLabelText("Price"));
    md.push({ type: "snapshot", seq: 2, engine_seq: 2, bids: [{ price: 9_990, qty: 20 }], asks: [{ price: 9_995, qty: 10 }] });
    rerender(<Slip rt={rt} now={1} />);
    expect(screen.getByLabelText("Price")).toHaveProperty("value", "99.96");
    expect(screen.getByRole("button", { name: /buy 10 limit 99\.96/i })).toBeTruthy();
  });

  it("follows the market while the price field is untouched", () => {
    const { rt, md } = runtime();
    const { rerender } = render(<Slip rt={rt} now={0} />);
    md.push({ type: "snapshot", seq: 2, engine_seq: 2, bids: [{ price: 9_990, qty: 20 }], asks: [{ price: 9_995, qty: 10 }] });
    rerender(<Slip rt={rt} now={1} />);
    expect(screen.getByRole("button", { name: /buy 10 limit 99\.86/i })).toBeTruthy();
  });

  it("sends a market sell with the typed quantity", () => {
    const { rt, os } = runtime();
    render(<Slip rt={rt} now={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Sell" }));
    fireEvent.click(screen.getByRole("button", { name: "Market" }));
    fireEvent.change(screen.getByLabelText("Quantity"), { target: { value: "25" } });
    fireEvent.click(screen.getByRole("button", { name: /sell 25 at market/i }));
    expect(os.sent).toEqual([{ type: "new_order", client_order_id: 1, side: "sell", order_type: "market", qty: 25 }]);
  });

  it("lists resting orders and amends or cancels them", () => {
    const { rt, os } = runtime();
    const { rerender } = render(<Slip rt={rt} now={0} />);
    act(() =>
      os.push({ type: "exec_report", kind: "ack", order_id: 42, client_order_id: 1, side: "buy", price: 9_990, last_qty: 0, leaves_qty: 12, reason: null, engine_seq: 3 }),
    );
    rerender(<Slip rt={rt} now={1} />);
    const row = screen.getByTestId("own-orders").querySelector('[data-order-id="42"]') as HTMLElement;
    expect(within(row).getByText("99.90")).toBeTruthy();
    expect(within(row).getByText("0/12")).toBeTruthy();

    fireEvent.click(within(row).getByRole("button", { name: "Amend order 42" }));
    fireEvent.change(screen.getByLabelText("Quantity"), { target: { value: "7" } });
    fireEvent.click(screen.getByRole("button", { name: /amend #42 to 7 @ 99\.90/i }));
    expect(os.sent.at(-1)).toEqual({ type: "amend", order_id: 42, price: null, qty: 7 });

    fireEvent.click(within(row).getByRole("button", { name: "Cancel order 42" }));
    expect(os.sent.at(-1)).toEqual({ type: "cancel", order_id: 42 });
  });

  it("will not send without a quantity", () => {
    const { rt, os } = runtime();
    render(<Slip rt={rt} now={0} />);
    fireEvent.change(screen.getByLabelText("Quantity"), { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: /^buy\s+limit/i }));
    expect(os.sent).toEqual([]);
    expect(screen.getByText("Enter a quantity in lots.")).toBeTruthy();
  });
});
