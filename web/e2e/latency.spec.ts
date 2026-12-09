import { expect, test } from "@playwright/test";
import type { Activity } from "./activity";
import { ensureActivity } from "./market";

let activity: Activity | null = null;

test.beforeAll(async () => {
  ({ activity } = await ensureActivity());
});

test.afterAll(() => activity?.stop());

test("latency lab draws the live histogram, ladder, series and rings from the gateway", async ({ page }) => {
  await page.goto("/latency");
  await expect(page).toHaveTitle("Latency lab · Tickforge");
  await expect(page.getByRole("link", { name: "Latency lab" })).toHaveAttribute("aria-current", "page");
  await expect(page.locator(".tf-page")).toHaveAttribute("data-lab", "live");

  // The gateway's window turns over every 10 s; with the market moving the next one has commands.
  const hist = page.getByTestId("histogram");
  await expect.poll(async () => Number(await hist.getAttribute("data-count")), { timeout: 30_000 }).toBeGreaterThan(0);
  await expect(hist.locator("rect:not(.lb-step)").first()).toBeVisible();
  await expect(hist.locator(".lb-step")).toHaveCount(6);
  await expect(hist.getByRole("img")).toHaveAttribute("aria-label", /^Histogram of [\d,]+ commands in the last \d+ s/);
  await expect(page.getByRole("heading", { level: 1 })).toContainText("Half the commands finish within");
  await expect(page.getByTestId("headline-p99")).not.toContainText("—");

  const ladder = page.getByTestId("ladder");
  await expect(ladder.locator("tbody").first().locator("tr")).toHaveCount(6);
  await expect(ladder.locator("tbody").first().locator("tr").first()).toContainText(/p50\s*[\d.,]+/);

  await expect.poll(async () => Number(await page.getByTestId("series").getAttribute("data-points")), { timeout: 15_000 }).toBeGreaterThan(1);
  await expect(page.getByTestId("series").locator("path.lb-l99").first()).toBeVisible();

  await expect(page.getByTestId("ring-inbound")).toContainText("65,536");
  await expect(page.getByTestId("ring-outbound")).toContainText("262,144");
  await expect(page.getByTestId("ring-inbound").locator("path")).toHaveCount(64);
});

test("latency lab shows the recorded comparisons and the release flamegraphs", async ({ page, request }) => {
  await page.goto("/latency");
  const rows = (id: string) => page.getByTestId(id).locator(".lb-db-group .lb-db-row");
  // Three scenarios and two books, four percentiles each.
  await expect(rows("before-after")).toHaveCount(12);
  await expect(rows("omission")).toHaveCount(8);

  const flames = page.getByTestId("flamegraphs");
  const imgs = flames.locator("img");
  await expect(imgs).toHaveCount(2);
  for (const img of await imgs.all()) {
    await img.scrollIntoViewIfNeeded();
    await expect.poll(() => img.evaluate((i: HTMLImageElement) => i.complete && i.naturalWidth)).toBeGreaterThan(0);
  }
  const href = await flames.getByRole("link", { name: "Open full size" }).first().getAttribute("href");
  expect(href).toMatch(/^\/flamegraphs\/\d+\.\d+\.\d+[^/]*\/[\w-]+\.svg$/);
  const svg = await request.get(href!);
  expect(svg.ok()).toBe(true);
  expect(svg.headers()["content-type"]).toContain("image/svg+xml");
});
