import { cleanup, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { BENCH, micros, millions } from "@/lib/benchmarks";
import { EngineReport, scenarioLabel } from "./EngineReport";

afterEach(cleanup);

describe("EngineReport", () => {
  it("leads with the book-only replay figure and its gain", () => {
    render(<EngineReport />);
    expect(screen.getByRole("heading", { level: 1 }).textContent).toBe(
      "Dense price levels and a slab push the book to 30.2 million commands a second",
    );
    expect(screen.getByTestId("headline-figure").textContent).toBe("30.2M");
    expect(screen.getByText("12.4M")).toBeTruthy();
    expect(screen.getAllByText("2.4×").length).toBeGreaterThan(0);
  });

  it("prints every load-harness row from the data file", () => {
    render(<EngineReport />);
    const table = screen.getByTestId("loadtest");
    const rows = within(table).getAllByRole("row").slice(1);
    expect(rows).toHaveLength(BENCH.loadtest.length);
    rows.forEach((row, i) => {
      const r = BENCH.loadtest[i];
      const text = row.textContent ?? "";
      for (const v of [millions(r.ordersPerSec), micros(r.p50), micros(r.p99), micros(r.p999), micros(r.max)]) {
        expect(text).toContain(v);
      }
    });
    expect(within(table).getByText("1.3×")).toBeTruthy();
    expect(within(table).getAllByRole("rowheader").map((h) => h.textContent)).toEqual([
      "Closed loop, 1,024 in flightidle: busy-spin",
      "Open loop, 1.0M/s offeredidle: spin, then park (default)",
      "Open loop, 1.0M/s offeredidle: busy-spin",
    ]);
  });

  it("shows the determinism hash, counts and every run", () => {
    render(<EngineReport />);
    expect(screen.getByTestId("determinism-hash").textContent).toBe("0x9b98f41b573bc4c5");
    expect(screen.getByText("Identical ×5")).toBeTruthy();
    for (const v of ["1,000,000", "18,478,244", "2,056,225", "377,841", "512"]) expect(screen.getAllByText(v).length).toBeGreaterThan(0);
    const runs = screen.getByRole("table", { name: "Determinism runs" });
    expect(within(runs).getAllByText("0x9b98f41b573bc4c5")).toHaveLength(5);
  });

  it("names the machine and says it was a busy desktop", () => {
    render(<EngineReport />);
    const m = screen.getByTestId("machine");
    expect(m.textContent).toContain("AMD Ryzen 5 7600 6-Core Processor");
    expect(m.textContent).toContain("rustc 1.99.1");
    expect(screen.getByText(/desktop with other applications running/)).toBeTruthy();
  });

  it("renders whatever the data file holds", () => {
    const data = {
      ...BENCH,
      micro: BENCH.micro.map((m) => (m.key === "replay" ? { ...m, dense: 41.5e6 } : m)),
      determinism: { ...BENCH.determinism, hash: "0x0123456789abcdef" },
    } as unknown as typeof BENCH;
    render(<EngineReport data={data} />);
    expect(screen.getByTestId("headline-figure").textContent).toBe("41.5M");
    expect(screen.getByTestId("determinism-hash").textContent).toBe("0x0123456789abcdef");
  });

  it("labels scenarios from the harness's mode and idle columns", () => {
    expect(scenarioLabel("closed (window 64)", "busy-spin")).toEqual({ title: "Closed loop, 64 in flight", sub: "idle: busy-spin" });
    expect(scenarioLabel("open (2.0M/s target)", "spin 1024 then park").title).toBe("Open loop, 2.0M/s offered");
    expect(scenarioLabel("odd", "nap").sub).toBe("idle: nap");
  });
});
