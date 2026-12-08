import { expect, test } from "@playwright/test";
import type { Activity } from "./activity";
import { ensureActivity, GATEWAY_URL } from "./market";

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
  // Live latency comes from the gateway's rolling window once it has one completed.
  await expect(page.getByTestId("latency-span")).toHaveText(/^µs, (last \d+ s|since start)$/);

  // A bid far behind the touch, so it rests even if a sweep moves the market meanwhile.
  const book = (await (await request.get(`${GATEWAY_URL}/book?depth=1`)).json()) as { bids: Array<{ price: number }> };
  const price = ((book.bids[0].price - 60) / 100).toFixed(2);
  await page.getByRole("button", { name: "Buy", exact: true }).click();
  await page.getByRole("button", { name: "Limit", exact: true }).click();
  // The untouched price follows the market; clear it first so the typed price always lands
  // as a change, then check the slip holds it before sending.
  const priceBox = page.getByLabel("Price");
  await priceBox.fill("");
  await priceBox.fill(price);
  await expect(priceBox).toHaveValue(price);
  await page.getByLabel("Quantity").fill("7");
  const place = page.getByRole("button", { name: `Buy 7 limit ${price}` });
  await expect(place).toBeEnabled();
  await place.click();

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
