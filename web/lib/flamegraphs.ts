// Flamegraph releases on disk: web/public/flamegraphs/<version>/manifest.json plus the SVGs
// it names, written by scripts/flamegraph.sh. Read on the server at request time; anything
// malformed is skipped rather than shown.

import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";

export interface FlameBook {
  name: string;
  title: string;
  /** File name inside the release directory. */
  svg: string;
  samples: number;
  ns_per_command: number;
}

export interface FlameRelease {
  version: string;
  seed: string;
  commands: number;
  rounds: number;
  frequency_hz: number;
  books: FlameBook[];
}

const VERSION_RE = /^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/;
const SVG_RE = /^[A-Za-z0-9_-]+\.svg$/;

// Not traced into the server bundle: the files are served from public/, which the image
// copies next to the server (deploy/web.Dockerfile).
export function flamegraphDir(): string {
  return path.join(/*turbopackIgnore: true*/ process.cwd(), "public", "flamegraphs");
}

/** Newest first: numeric major.minor.patch, then a release before its pre-releases. */
export function compareVersions(a: string, b: string): number {
  const pa = a.split(/[-+]/)[0].split(".").map(Number);
  const pb = b.split(/[-+]/)[0].split(".").map(Number);
  for (let i = 0; i < 3; i++) if (pa[i] !== pb[i]) return pb[i] - pa[i];
  const preA = a.includes("-");
  const preB = b.includes("-");
  if (preA !== preB) return preA ? 1 : -1;
  return b.localeCompare(a);
}

const num = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0;

/** A manifest checked field by field; null when anything is missing or out of shape. */
export function parseManifest(raw: unknown, version: string, files: ReadonlySet<string>): FlameRelease | null {
  if (!raw || typeof raw !== "object") return null;
  const m = raw as Record<string, unknown>;
  if (m.version !== version || typeof m.seed !== "string") return null;
  if (!num(m.commands) || !num(m.rounds) || !num(m.frequency_hz) || !Array.isArray(m.books)) return null;
  const books: FlameBook[] = [];
  for (const b of m.books as unknown[]) {
    if (!b || typeof b !== "object") return null;
    const x = b as Record<string, unknown>;
    if (typeof x.name !== "string" || typeof x.title !== "string" || typeof x.svg !== "string") return null;
    if (!SVG_RE.test(x.svg) || !files.has(x.svg) || !num(x.samples) || !num(x.ns_per_command)) return null;
    books.push({ name: x.name, title: x.title, svg: x.svg, samples: x.samples, ns_per_command: x.ns_per_command });
  }
  if (!books.length) return null;
  return { version, seed: m.seed, commands: m.commands, rounds: m.rounds, frequency_hz: m.frequency_hz, books };
}

/** Every well-formed release under `dir`, newest first. */
export function listFlameReleases(dir = flamegraphDir()): FlameRelease[] {
  if (!existsSync(dir)) return [];
  const out: FlameRelease[] = [];
  for (const e of readdirSync(dir, { withFileTypes: true })) {
    if (!e.isDirectory() || !VERSION_RE.test(e.name)) continue;
    const rel = path.join(/*turbopackIgnore: true*/ dir, e.name);
    try {
      const files = new Set(readdirSync(rel));
      if (!files.has("manifest.json")) continue;
      const m = parseManifest(JSON.parse(readFileSync(path.join(/*turbopackIgnore: true*/ rel, "manifest.json"), "utf8")), e.name, files);
      if (m) out.push(m);
    } catch {
      // Unreadable or not JSON: leave the release out.
    }
  }
  return out.sort((a, b) => compareVersions(a.version, b.version));
}

/** Public URL of a book's SVG. Both parts were checked against strict patterns. */
export function flameUrl(r: FlameRelease, b: FlameBook): string {
  return `/flamegraphs/${r.version}/${b.svg}`;
}
