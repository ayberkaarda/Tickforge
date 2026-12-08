import { expect, test } from "@playwright/test";
import type { Activity } from "./activity";
import { ensureActivity, GATEWAY_URL, p } from "./market";

let activity: Activity | null = null;
let bots = false;

test.beforeAll(async () => {
  ({ activity, bots } = await ensureActivity());
});

test.afterAll(() => activity?.stop());

test("terminal loads live and an order goes in, is amended and cancelled", async ({ page, request }) => {
  await page.goto("/");
  const root = page.locator(".tf-page");
  await expect(root).toHaveAttribute("data-feed", "live");
  await expect(root).toHaveAttribute("data-session", "live");
  await expect.poll(async () => Number(await root.getAttribute("data-levels"))).toBeGreaterThan(4);
  await expect(page.getByRole("heading", { level: 1 })).not.toHaveText(/Waiting/);
  await expect(page.getByTestId("tape").locator(".tf-trade").first()).toBeVisible();

  // A bid well behind the touch, so it rests.
  const book = (await (await request.get(`${GATEWAY_URL}/book?depth=1`)).json()) as { bids: Array<{ price: number }> };
  const price = ((book.bids[0].price - 12) / 100).toFixed(2);
  await page.getByRole("button", { name: "Buy", exact: true }).click();
  await page.getByRole("button", { name: "Limit", exact: true }).click();
  await page.getByLabel("Price").fill(price);
  await page.getByLabel("Quantity").fill("7");
  await page.getByRole("button", { name: `Buy 7 limit ${price}` }).click();

  const own = page.getByTestId("own-orders");
  const row = own.locator(".tf-own-row").filter({ hasText: price });
  await expect(row).toHaveCount(1);
  await expect(row).toContainText("0/7");
  await expect(page.getByTestId("executions")).toContainText(`7 @ ${price} placed`);

  await row.getByRole("button", { name: /^Amend order/ }).click();
  await page.getByLabel("Quantity").fill("5");
  await page.getByRole("button", { name: new RegExp(`^Amend #\\d+ to 5 @ ${price.replace(".", "\\.")}`) }).click();
  await expect(row).toContainText("0/5");

  await row.getByRole("button", { name: /^Cancel order/ }).click();
  await expect(row).toHaveCount(0);
  await expect(page.getByTestId("executions")).toContainText("cancelled");

  // A small market order trades against the book.
  await page.getByRole("button", { name: "Sell", exact: true }).click();
  await page.getByRole("button", { name: "Market", exact: true }).click();
  await page.getByLabel("Quantity").fill("1");
  await page.getByRole("button", { name: "Sell 1 at market" }).click();
  await expect(page.getByTestId("executions")).toContainText(/1 @ \d+\.\d{2} filled/);

  test.info().annotations.push({ type: "activity", description: bots ? "demo bots" : "local activity driver" });
});

test("depth and ladder redraw at 60 fps while the market moves", async ({ page }) => {
  await page.goto("/");
  const root = page.locator(".tf-page");
  await expect(root).toHaveAttribute("data-feed", "live");
  await page.waitForTimeout(1500);

  const seqBefore = await page.evaluate(() => document.querySelector(".tf-mast-right .tf-steel")?.textContent ?? "");
  await page.evaluate(() => {
    window.__tfPerf!.reset();
    window.__tfPerf!.marks = true;
  });
  if (activity) setTimeout(() => activity?.sweep(), 1500);
  await page.waitForTimeout(5000);
  const r = await page.evaluate(() => {
    const perf = window.__tfPerf!;
    perf.marks = false;
    return {
      frames: perf.frames.slice(),
      draws: performance.getEntriesByName("tf-draw").map((e) => e.duration),
      marks: performance.getEntriesByName("tf-frame").length,
    };
  });
  const seqAfter = await page.evaluate(() => document.querySelector(".tf-mast-right .tf-steel")?.textContent ?? "");

  const frames = r.frames.slice(1);
  const mean = frames.reduce((a, b) => a + b, 0) / frames.length;
  const summary = {
    frames: frames.length,
    fps: +(1000 / mean).toFixed(1),
    p50FrameMs: +p(frames, 0.5).toFixed(2),
    p95FrameMs: +p(frames, 0.95).toFixed(2),
    p99FrameMs: +p(frames, 0.99).toFixed(2),
    p95DrawMs: +p(r.draws, 0.95).toFixed(2),
    maxDrawMs: +Math.max(...r.draws).toFixed(2),
    marks: r.marks,
    activity: bots ? "demo bots" : "local activity driver",
  };
  console.log(`perf ${JSON.stringify(summary)}`);
  await test.info().attach("perf.json", { body: JSON.stringify(summary, null, 2), contentType: "application/json" });

  expect(seqAfter).not.toBe(seqBefore);
  expect(r.marks).toBeGreaterThan(200);
  expect(frames.length).toBeGreaterThan(250);
  expect(summary.p95FrameMs).toBeLessThan(20);
  expect(summary.p95DrawMs).toBeLessThan(8);
});
