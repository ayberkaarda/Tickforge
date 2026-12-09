// Screenshots of the real running terminal for the docs: calm, then mid-sweep.
// Opt-in (SCREENSHOTS=1) so CI does not rewrite them.

import path from "node:path";
import { expect, test } from "@playwright/test";
import { ordersPerSec, startActivity, sweepBook, type Activity } from "./activity";
import { GATEWAY_URL, GATEWAY_WS } from "./market";

const OUT = process.env.SCREENSHOT_DIR ?? path.resolve(process.cwd(), "..", "docs", "images");

test.skip(!process.env.SCREENSHOTS, "set SCREENSHOTS=1 to capture the docs screenshots");

let activity: Activity | null = null;

test.beforeAll(async () => {
  // Without the bots, drive the market locally; the screenshots pick their own sweep moment.
  if ((await ordersPerSec(GATEWAY_URL)) < 5) activity = await startActivity({ wsUrl: GATEWAY_WS, sweepEveryMs: 0 });
});

test.afterAll(() => activity?.stop());

test("calm and sweep", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".tf-page")).toHaveAttribute("data-feed", "live");
  // Let a few seconds of trades fill the tape and any earlier sweep cool down completely.
  await page.waitForTimeout(8000);
  await expect(page.locator(".tf-kicker")).toHaveText("Market report", { timeout: 20_000 });
  await page.screenshot({ path: path.join(OUT, "terminal.png") });

  if (activity) activity.sweep("buy");
  else await sweepBook(GATEWAY_URL, GATEWAY_WS, "buy", 5);
  await expect(page.locator(".tf-kicker")).toHaveText(/^Pour at/, { timeout: 5000 });
  await page.waitForTimeout(250);
  await page.screenshot({ path: path.join(OUT, "terminal-sweep.png") });
});

test("latency lab", async ({ page }) => {
  await page.goto("/latency");
  // Wait for a window with commands and the one before it, so the outline shows too.
  await expect.poll(async () => Number(await page.getByTestId("histogram").getAttribute("data-count")), { timeout: 30_000 }).toBeGreaterThan(0);
  await expect(page.locator(".lb-prev").first()).toBeAttached({ timeout: 30_000 });
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({ path: path.join(OUT, "latency.png"), fullPage: true });
});

test("engine report", async ({ page }) => {
  await page.goto("/engine");
  await expect(page.getByTestId("determinism-hash")).toBeVisible();
  // Fonts are self-hosted; wait for them so the shot shows the real faces.
  await page.evaluate(() => document.fonts.ready);
  await page.screenshot({ path: path.join(OUT, "engine.png"), fullPage: true });
});
