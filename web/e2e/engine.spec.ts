import { expect, test } from "@playwright/test";

// The Engine report is static (figures from lib/benchmarks.ts), so it needs no market.
test("engine page shows the benchmarks and the determinism hash", async ({ page }) => {
  await page.goto("/engine");
  await expect(page).toHaveTitle("Engine · Tickforge");
  await expect(page.getByRole("link", { name: "Engine" })).toHaveAttribute("aria-current", "page");
  await expect(page.getByRole("heading", { level: 1 })).toContainText("million commands a second");
  await expect(page.getByTestId("determinism-hash")).toHaveText("0x9b98f41b573bc4c5");
  await expect(page.getByTestId("loadtest").locator("tbody tr")).toHaveCount(6);
  await expect(page.getByTestId("machine")).toContainText("Ryzen");
});
