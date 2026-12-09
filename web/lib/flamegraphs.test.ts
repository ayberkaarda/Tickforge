// @vitest-environment node
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { compareVersions, flamegraphDir, flameUrl, listFlameReleases, parseManifest } from "./flamegraphs";

const manifest = (version: string, books = [{ name: "baseline", title: "Baseline", svg: "baseline.svg", samples: 10, ns_per_command: 55.1 }]) => ({
  version,
  seed: "0x1",
  commands: 1000,
  rounds: 2,
  frequency_hz: 250,
  books,
});

let dir = "";

function release(version: string, m: unknown, files = ["baseline.svg"]) {
  const d = path.join(dir, version);
  mkdirSync(d, { recursive: true });
  for (const f of files) writeFileSync(path.join(d, f), "<svg/>");
  writeFileSync(path.join(d, "manifest.json"), typeof m === "string" ? m : JSON.stringify(m));
}

describe("flamegraph releases", () => {
  beforeEach(() => {
    dir = mkdtempSync(path.join(tmpdir(), "flame-"));
  });
  afterEach(() => rmSync(dir, { recursive: true, force: true }));

  it("lists well-formed releases newest first", () => {
    release("0.1.0", manifest("0.1.0"));
    release("0.10.0", manifest("0.10.0"));
    release("0.2.0", manifest("0.2.0"));
    release("0.2.0-rc.1", manifest("0.2.0-rc.1"));
    expect(listFlameReleases(dir).map((r) => r.version)).toEqual(["0.10.0", "0.2.0", "0.2.0-rc.1", "0.1.0"]);
  });

  it("skips anything malformed instead of showing it", () => {
    release("0.1.0", manifest("0.1.0"));
    release("0.3.0", "not json");
    release("0.4.0", manifest("0.9.9"));
    release("0.5.0", manifest("0.5.0"), []);
    release("0.6.0", manifest("0.6.0", [{ name: "x", title: "X", svg: "../secret.svg", samples: 1, ns_per_command: 1 }]));
    release("latest", manifest("latest"));
    mkdirSync(path.join(dir, "0.7.0"));
    expect(listFlameReleases(dir).map((r) => r.version)).toEqual(["0.1.0"]);
  });

  it("is empty when the directory is missing", () => {
    expect(listFlameReleases(path.join(dir, "nope"))).toEqual([]);
  });

  it("reads the committed release and builds its public URLs", () => {
    const rs = listFlameReleases(flamegraphDir());
    if (!rs.length) return;
    const r = rs[0];
    expect(r.books.length).toBeGreaterThan(0);
    for (const b of r.books) expect(flameUrl(r, b)).toBe(`/flamegraphs/${r.version}/${b.svg}`);
  });
});

describe("manifest parsing", () => {
  it("checks every field", () => {
    const files = new Set(["baseline.svg"]);
    expect(parseManifest(manifest("1.0.0"), "1.0.0", files)?.books[0].ns_per_command).toBe(55.1);
    expect(parseManifest({ ...manifest("1.0.0"), commands: -1 }, "1.0.0", files)).toBeNull();
    expect(parseManifest({ ...manifest("1.0.0"), books: [] }, "1.0.0", files)).toBeNull();
    expect(parseManifest(null, "1.0.0", files)).toBeNull();
  });

  it("orders versions numerically", () => {
    expect(["0.9.0", "0.10.0", "1.0.0"].sort(compareVersions)).toEqual(["1.0.0", "0.10.0", "0.9.0"]);
  });
});
