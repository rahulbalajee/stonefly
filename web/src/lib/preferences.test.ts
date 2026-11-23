import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { blockLocalStorage } from "@/test/storage";
import {
  applyPreferences,
  browserStorage,
  DEFAULT_PREFERENCES,
  loadPreferences,
  parsePreferences,
  STORAGE_KEY,
  savePreferences,
  TEXT_SCALE,
} from "./preferences";

describe("parsePreferences", () => {
  it.each([
    ["nothing stored", null],
    ["corrupt JSON", "{not json"],
    ["a JSON scalar", "42"],
    ["JSON null", "null"],
  ])("falls back to the defaults for %s", (_label, raw) => {
    expect(parsePreferences(raw)).toEqual(DEFAULT_PREFERENCES);
  });

  it("keeps valid fields and replaces unknown ones individually", () => {
    expect(parsePreferences(JSON.stringify({ theme: "dark", textSize: "huge" }))).toEqual({
      theme: "dark",
      textSize: "default",
    });
  });
});

describe("storage", () => {
  it("round trips through localStorage", () => {
    savePreferences(window.localStorage, { theme: "light", textSize: "larger" });
    expect(loadPreferences(window.localStorage)).toEqual({ theme: "light", textSize: "larger" });
  });

  it("treats a localStorage getter that throws as no storage", () => {
    const restore = blockLocalStorage();
    try {
      expect(() => window.localStorage).toThrow();
      expect(browserStorage()).toBeUndefined();
      expect(loadPreferences(browserStorage())).toEqual(DEFAULT_PREFERENCES);
      expect(() => savePreferences(browserStorage(), DEFAULT_PREFERENCES)).not.toThrow();
    } finally {
      restore();
    }
    expect(browserStorage()).toBe(window.localStorage);
  });

  it("survives storage that throws", () => {
    const broken = {
      getItem: () => {
        throw new Error("denied");
      },
      setItem: () => {
        throw new Error("denied");
      },
    } as unknown as Storage;
    expect(loadPreferences(broken)).toEqual(DEFAULT_PREFERENCES);
    expect(() => savePreferences(broken, DEFAULT_PREFERENCES)).not.toThrow();
  });
});

describe("applyPreferences", () => {
  const root = document.documentElement;

  it("follows the system when the theme is system", () => {
    applyPreferences(root, { theme: "system", textSize: "default" }, true);
    expect(root).toHaveClass("dark");
    applyPreferences(root, { theme: "system", textSize: "default" }, false);
    expect(root).not.toHaveClass("dark");
  });

  it("an explicit theme wins over the system", () => {
    applyPreferences(root, { theme: "light", textSize: "default" }, true);
    expect(root).not.toHaveClass("dark");
    expect(root.style.colorScheme).toBe("light");
  });

  it("scales the root font size", () => {
    applyPreferences(root, { theme: "light", textSize: "larger" }, false);
    expect(root.style.fontSize).toBe("125%");
  });
});

describe("public/preferences.js", () => {
  // The pre-paint script cannot import this module, so it repeats the key and the scale.
  // Vitest runs from the web/ directory.
  const script = readFileSync(join(process.cwd(), "public", "preferences.js"), "utf8");

  it("uses the same storage key", () => {
    expect(script).toContain(`"${STORAGE_KEY}"`);
  });

  it("uses the same text scale", () => {
    for (const [size, scale] of Object.entries(TEXT_SCALE)) {
      expect(script).toContain(`${size}: "${scale}"`);
    }
  });
});
