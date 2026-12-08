import { defineConfig, devices } from "@playwright/test";

// Runs against an already running stack (docker compose, or `pnpm dev` with a gateway):
// WEB_URL is the terminal, GATEWAY_URL the gateway's HTTP address as the test host sees it.
export default defineConfig({
  testDir: "./e2e",
  testMatch: /.*\.spec\.ts$/,
  timeout: 90_000,
  expect: { timeout: 15_000 },
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  reporter: [["list"]],
  use: {
    baseURL: process.env.WEB_URL ?? "http://localhost:3000",
    headless: true,
    viewport: { width: 1440, height: 920 },
    // Kept for failed tests (uploaded by CI). The frame-timing test turns it off: tracing
    // costs main-thread time and would distort what it measures.
    trace: "retain-on-failure",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"], viewport: { width: 1440, height: 920 } } }],
});
