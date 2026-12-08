import { readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { BENCH, gain, loadtestScenarios, micros, millions } from "./benchmarks";
import { parseCriterionTable, parseLoadtestReport, parseRate } from "./loadtest-report";

// Vitest runs from web/; the reports live in the repository's docs/.
const doc = (rel: string) => readFileSync(path.resolve(process.cwd(), "..", "docs", rel), "utf8");

describe("benchmark data matches its sources", () => {
  const report = parseLoadtestReport(doc("benchmarks/results.md"));

  it("has every load-harness row of docs/benchmarks/results.md, in order", () => {
    expect(report.rows).toHaveLength(BENCH.loadtest.length);
    report.rows.forEach((r, i) => {
      const d = BENCH.loadtest[i];
      expect({ ...d, ordersPerSec: Math.round(d.ordersPerSec) }).toEqual(r);
    });
  });

  it("names the machine and date of that report", () => {
    expect(report.generatedOn).toBe(BENCH.measuredOn);
    expect(report.machine.CPU).toBe(BENCH.machine.cpu);
    expect(report.machine.Cores).toBe(BENCH.machine.cores);
    expect(report.machine.OS).toBe(BENCH.machine.os);
    expect(report.machine.Rust).toBe(BENCH.machine.rust);
  });

  it("has the criterion medians of ADR 0003", () => {
    const table = parseCriterionTable(doc("adr/0003-optimised-book.md"));
    expect(table.size).toBe(BENCH.micro.length);
    for (const m of BENCH.micro) expect(table.get(m.name)).toEqual([m.baseline, m.dense]);
  });
});

describe("benchmark helpers", () => {
  it("parses the report's rates", () => {
    expect(parseRate("14.62M")).toBe(14_620_000);
    expect(parseRate("12.6M/s")).toBe(12_600_000);
    expect(parseRate("950.3k")).toBe(950_300);
  });

  it("pairs baseline and dense per scenario", () => {
    const s = loadtestScenarios();
    expect(s).toHaveLength(3);
    expect(s[0].mode).toMatch(/^closed/);
    expect(s.every((x) => x.baseline.book === "baseline" && x.dense.book === "dense")).toBe(true);
  });

  it("formats figures the way the page prints them", () => {
    expect(millions(19.51e6)).toBe("19.5M");
    expect(millions(1e6)).toBe("1.00M");
    expect(micros(0.6)).toBe("0.60");
    expect(micros(57.92)).toBe("57.9");
    expect(micros(3276.8)).toBe("3,277");
    expect(gain(12.4e6, 30.2e6).toFixed(1)).toBe("2.4");
  });
});
