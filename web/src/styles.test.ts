import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { cwd } from "node:process";
import { describe, expect, it } from "vitest";

/**
 * The design tokens as written (vitest runs in web/), measured the way a reader sees them:
 * WCAG 1.4.3 (text 4.5:1) and 1.4.11 (status marks, control edges and the focus ring 3:1),
 * in both themes, on every surface the console draws on. ADR 0021 lists the same table.
 */
const css = readFileSync(join(cwd(), "src", "styles.css"), "utf8");

type Rgb = [number, number, number];
interface Oklch {
  l: number;
  c: number;
  h: number;
}

/** OKLCH to linear sRGB, clipped to the gamut as a display would. */
function linearRgb({ l, c, h }: Oklch): Rgb {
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

function contrast(x: Oklch, y: Oklch): number {
  return contrastOf(linearRgb(x), linearRgb(y));
}

function contrastOf(x: Rgb, y: Rgb): number {
  const luminance = ([r, g, b]: Rgb) => 0.2126 * r + 0.7152 * g + 0.0722 * b;
  const [hi, lo] = [luminance(x), luminance(y)].sort((p, q) => q - p) as [number, number];
  return (hi + 0.05) / (lo + 0.05);
}

/** `fore` drawn at `alpha` over `back`, blended as a browser blends them, in encoded sRGB. */
function over(fore: Oklch, alpha: number, back: Oklch): Rgb {
  const encode = (v: number) => (v <= 0.0031308 ? 12.92 * v : 1.055 * v ** (1 / 2.4) - 0.055);
  const decode = (v: number) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4);
  const [f, b] = [linearRgb(fore), linearRgb(back)];
  return f.map((c, i) => decode(alpha * encode(c) + (1 - alpha) * encode(b[i] as number))) as Rgb;
}

/**
 * The input's placeholder as its class writes it: `placeholder:text-<token>`, with an opacity
 * (`/<percent>`) or without.
 */
const placeholder = readFileSync(join(cwd(), "src", "components", "ui", "input.tsx"), "utf8").match(
  /placeholder:text-([\w-]+)(?:\/(\d+))?/,
);

/** A theme's colour tokens, from the first block with this selector. */
function tokens(selector: string): Record<string, Oklch> {
  const body = css.match(new RegExp(`${selector}\\s*\\{([^}]*)\\}`))?.[1] ?? "";
  const found: Record<string, Oklch> = {};
  for (const [, name, l, c, h] of body.matchAll(
    /--([\w-]+):\s*oklch\(([\d.]+)\s+([\d.]+)\s+([\d.]+)\)/g,
  )) {
    found[name as string] = { l: Number(l), c: Number(c), h: Number(h) };
  }
  return found;
}

/** Where text and marks are drawn: the page, the sidebar, cards, and the raised parts of cards. */
const PANELS = ["background", "sidebar", "surface", "surface-raised"] as const;
const STATUSES = ["up", "degraded", "down", "unknown"] as const;
const TINTS = STATUSES.map((status) => `tint-${status}`);

describe.each([
  ["light", ":root"],
  ["dark", "\\.dark"],
])("the %s theme", (_, selector) => {
  const theme = tokens(selector);
  const ratio = (what: string, on: string) => {
    const fore = theme[what];
    const back = theme[on];
    if (fore === undefined || back === undefined) throw new Error(`no token ${what} or ${on}`);
    return contrast(fore, back);
  };

  it.each([...PANELS, ...TINTS, "accent-soft"])(
    "body and muted text read 4.5:1 on %s",
    (surface) => {
      expect(ratio("foreground", surface)).toBeGreaterThanOrEqual(4.5);
      expect(ratio("muted", surface)).toBeGreaterThanOrEqual(4.5);
    },
  );

  it.each(PANELS)("links, errors and the focus ring stand out on %s", (surface) => {
    expect(ratio("accent", surface)).toBeGreaterThanOrEqual(4.5);
    expect(ratio("danger", surface)).toBeGreaterThanOrEqual(4.5);
    expect(ratio("focus", surface)).toBeGreaterThanOrEqual(3);
  });

  it("a primary button's text reads 4.5:1 on it, and an error on a down tint", () => {
    expect(ratio("accent-foreground", "accent")).toBeGreaterThanOrEqual(4.5);
    expect(ratio("danger", "tint-down")).toBeGreaterThanOrEqual(4.5);
  });

  it.each(STATUSES)("a %s mark stands out 3:1 on every panel and on its own tint", (status) => {
    for (const surface of [...PANELS, `tint-${status}`]) {
      expect(ratio(`status-${status}`, surface)).toBeGreaterThanOrEqual(3);
    }
  });

  it("an advisory mark stands out 3:1 where advisories are drawn", () => {
    for (const surface of ["background", "surface", "surface-raised"]) {
      expect(ratio("advisory", surface)).toBeGreaterThanOrEqual(3);
    }
  });

  it.each(PANELS)("a control's edge stands out 3:1 on %s", (surface) => {
    expect(ratio("line-strong", surface)).toBeGreaterThanOrEqual(3);
  });

  it("a status shown as not live is dimmed, yet its mark stands out 3:1 and its word 4.5:1", () => {
    // Inside a NotLive region a status is drawn in these tokens, never faded: opacity took
    // the words of the pills under 4.5:1 and most marks under 3:1.
    for (const surface of [...PANELS, ...TINTS, "accent-soft"]) {
      expect(ratio("stale", surface)).toBeGreaterThanOrEqual(3);
      expect(ratio("muted", surface)).toBeGreaterThanOrEqual(4.5);
    }
    // A grey, and quieter than any live mark, so it never reads as a current status.
    expect(theme["stale"]?.c).toBeLessThanOrEqual(0.01);
    for (const status of STATUSES) {
      expect(ratio("stale", "surface")).toBeLessThan(ratio(`status-${status}`, "surface"));
    }
  });

  it("a placeholder reads 4.5:1 on the input it is drawn in", () => {
    // The input class is the source: a lighter token or a lower percent there fails here.
    expect(placeholder, "no placeholder:text-<token> in input.tsx").not.toBeNull();
    const [, token = "", percent = "100"] = placeholder ?? [];
    const [fore, input] = [theme[token], theme["surface"]];
    if (fore === undefined || input === undefined) throw new Error(`no token ${token} or surface`);
    const drawn = over(fore, Number(percent) / 100, input);
    expect(contrastOf(drawn, linearRgb(input))).toBeGreaterThanOrEqual(4.5);
  });

  it("defines its own overlay, the page dimmed behind a dialog", () => {
    const block = css.match(new RegExp(`${selector}\\s*\\{([^}]*)\\}`))?.[1] ?? "";
    expect(block).toMatch(/--overlay:\s*oklch\([^)]*\/\s*[\d.]+\)/);
  });

  it("unknown is neutral: a grey, never a hue that reads as a verdict", () => {
    const unknown = theme["status-unknown"];
    expect(unknown).toBeDefined();
    expect(unknown?.c).toBeLessThanOrEqual(0.05);
    for (const status of ["up", "degraded", "down"]) {
      expect(theme[`status-${status}`]?.c).toBeGreaterThan(0.1);
    }
  });
});

describe("the type scale", () => {
  it("sets every size in rem, so the text-size control scales it", () => {
    const theme = css.match(/@theme inline\s*\{([\s\S]*?)\n\}/)?.[1] ?? "";
    const sizes = [...theme.matchAll(/--text-[\w-]+:\s*([^;]+);/g)].map(([, value]) => value);
    expect(sizes.length).toBeGreaterThan(0);
    for (const size of sizes) {
      expect(size?.trim()).toMatch(/^[\d.]+(rem)?$/);
    }
  });
});

/** A colour utility on Tailwind's own palette (black and white included), which no theme sets. */
const PALETTE_CLASS =
  /\b(?:bg|text|border(?:-[trblxyse])?|ring|outline|fill|stroke|from|via|to|shadow|decoration|accent|caret|divide|placeholder)-(?:black|white|slate|gray|zinc|neutral|stone|red|orange|amber|yellow|lime|green|emerald|teal|cyan|sky|blue|indigo|violet|purple|fuchsia|pink|rose)\b/g;

describe("colours in components", () => {
  it("come from the theme's tokens, never Tailwind's palette", () => {
    // A palette colour looks the same in both themes and escapes every pairing above.
    const source = join(cwd(), "src");
    const components = readdirSync(source, { recursive: true, encoding: "utf8" }).filter(
      (file) => file.endsWith(".tsx") && !file.includes(".test."),
    );
    expect(components.length).toBeGreaterThan(10);
    const found = components.flatMap((file) =>
      [...readFileSync(join(source, file), "utf8").matchAll(PALETTE_CLASS)].map(
        ([utility]) => `${file}: ${utility}`,
      ),
    );
    expect(found).toEqual([]);
  });
});
