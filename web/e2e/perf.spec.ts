// Frame timing of the canvas loop while the market moves. Its own file so tracing can be
// off here (tracing costs main-thread time) while other specs keep traces on failure.

import { expect, test } from "@playwright/test";
import type { Activity } from "./activity";
import { ensureActivity, p } from "./market";

test.use({ trace: "off" });

let activity: Activity | null = null;
let bots = false;

test.beforeAll(async () => {
  ({ activity, bots } = await ensureActivity());
});

test.afterAll(() => activity?.stop());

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
