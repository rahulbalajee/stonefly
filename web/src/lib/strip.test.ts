import { readFileSync } from "node:fs";
import { join } from "node:path";
import { cwd } from "node:process";
import { describe, expect, it } from "vitest";
import { CELL_HEIGHT, provisionalIndex, stripRuns, stripSummary } from "./strip";

// The stylesheet as written (vitest runs in web/), so a change to a colour token is measured.
const css = readFileSync(join(cwd(), "src", "styles.css"), "utf8");

describe("status strips", () => {
  it("say what they show in runs, and which minutes are still counting", () => {
    const cells = [null, null, "up", "up", "up", "down", "down"] as const;
    expect(stripRuns(cells).map((r) => [r.status, r.length])).toEqual([
      [null, 2],
      ["up", 3],
      ["down", 2],
    ]);
    expect(stripSummary(cells, 5)).toBe(
      "Last 7 minutes, oldest first: no data for 2 min, up for 3 min, down for 2 min. The last 2 min are still counting.",
    );
    expect(stripSummary(cells, 7)).not.toContain("still counting");
  });

  it("find the first open minute from the strip's own times", () => {
    expect(provisionalIndex("2027-01-15T07:01:00Z", "2027-01-15T07:56:00Z")).toBe(55);
    expect(provisionalIndex("2027-01-15T07:01:00Z", "2027-01-15T06:00:00Z")).toBe(0);
  });
});

/**
 * WCAG 1.4.1 and 1.4.11: a strip must not rely on colour alone, and each status colour, as a
 * graphical object, needs a 3:1 contrast with what it is drawn on, in both themes.
 */
describe("status cells", () => {
  it("each have their own height, the worse the taller, so colour is never the only sign", () => {
    const heights = [
      CELL_HEIGHT.none,
      CELL_HEIGHT.up,
      CELL_HEIGHT.unknown,
      CELL_HEIGHT.degraded,
      CELL_HEIGHT.down,
    ];
    expect(heights).toEqual(heights.toSorted((a, b) => a - b));
    expect(CELL_HEIGHT.down).toBe(100);
    // Far enough apart to tell at a glance on a wall, not by measuring.
    for (let i = 1; i < heights.length; i += 1) {
      expect((heights[i] ?? 0) - (heights[i - 1] ?? 0)).toBeGreaterThanOrEqual(15);
    }
  });
});

type Rgb = [number, number, number];

/** OKLCH to linear sRGB, clipped to the gamut as a display would. */
function linearRgb(l: number, c: number, h: number): Rgb {
  const a = c * Math.cos((h * Math.PI) / 180);
  const b = c * Math.sin((h * Math.PI) / 180);
  const l1 = (l + 0.3963377774 * a + 0.2158037573 * b) ** 3;
  const m1 = (l - 0.1055613458 * a - 0.0638541728 * b) ** 3;
  const s1 = (l - 0.0894841775 * a - 1.291485548 * b) ** 3;
  const clip = (v: number) => Math.min(1, Math.max(0, v));
  return [
    clip(4.0767416621 * l1 - 3.3077115913 * m1 + 0.2309699292 * s1),
    clip(-1.2684380046 * l1 + 2.6097574011 * m1 - 0.3413193965 * s1),
    clip(-0.0041960863 * l1 - 0.7034186147 * m1 + 1.707614701 * s1),
  ];
}

/** WCAG contrast ratio of two colours in linear light. */
function contrast(x: Rgb, y: Rgb): number {
  const luminance = ([r, g, b]: Rgb) => 0.2126 * r + 0.7152 * g + 0.0722 * b;
  const [hi, lo] = [luminance(x), luminance(y)].sort((p, q) => q - p) as [number, number];
  return (hi + 0.05) / (lo + 0.05);
}

/** A theme's tokens, from the stylesheet itself. */
function tokens(block: string): Record<string, Rgb> {
  const body = css.match(new RegExp(`${block}\\s*\\{([^}]*)\\}`))?.[1] ?? "";
  const found: Record<string, Rgb> = {};
  for (const [, name, l, c, h] of body.matchAll(
    /--([\w-]+):\s*oklch\(([\d.]+)\s+([\d.]+)\s+([\d.]+)\)/g,
  )) {
    found[name as string] = linearRgb(Number(l), Number(c), Number(h));
  }
  return found;
}

describe.each([
  ["light", ":root"],
  ["dark", "\\.dark"],
])("in the %s theme", (_, block) => {
  const theme = tokens(block);
  const surfaces = ["surface", "background", "surface-raised"];

  it("measures what it reads (white on black is 21:1)", () => {
    expect(contrast(linearRgb(1, 0, 0), linearRgb(0, 0, 0))).toBeCloseTo(21, 1);
    expect(surfaces.every((surface) => theme[surface] !== undefined)).toBe(true);
  });

  it.each(["up", "degraded", "down", "unknown"])(
    "a %s cell stands out 3:1 from every surface a strip is drawn on",
    (status) => {
      const colour = theme[`status-${status}`] as Rgb;
      for (const surface of surfaces) {
        expect(contrast(colour, theme[surface] as Rgb)).toBeGreaterThanOrEqual(3);
      }
    },
  );

  it("a minute without data is marked 3:1 too", () => {
    for (const surface of surfaces) {
      expect(contrast(theme["muted"] as Rgb, theme[surface] as Rgb)).toBeGreaterThanOrEqual(3);
    }
  });
});
