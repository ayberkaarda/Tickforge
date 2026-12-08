/**
 * The terminal's shape glyphs, drawn rather than typed so every face renders them alike:
 * up = buyer took (▲), down = seller hit (▽, open), bid = solid down (▼), own = ◆.
 */
export type GlyphKind = "up" | "down" | "bid" | "own";

const PATHS: Record<GlyphKind, { d: string; fill: boolean }> = {
  up: { d: "M5 1 9.3 9H.7Z", fill: true },
  down: { d: "M1.3 1.6h7.4L5 8.6Z", fill: false },
  bid: { d: "M.7 1h8.6L5 9Z", fill: true },
  own: { d: "M5 .6 9.4 5 5 9.4.6 5Z", fill: true },
};

export function Glyph({ kind, label, size = 9 }: { kind: GlyphKind; label?: string; size?: number }) {
  const p = PATHS[kind];
  return (
    <svg
      className="tf-glyph"
      width={size}
      height={size}
      viewBox="0 0 10 10"
      role={label ? "img" : undefined}
      aria-label={label}
      aria-hidden={label ? undefined : true}
    >
      <path d={p.d} fill={p.fill ? "currentColor" : "none"} stroke={p.fill ? "none" : "currentColor"} strokeWidth={p.fill ? 0 : 1.3} strokeLinejoin="round" />
    </svg>
  );
}
