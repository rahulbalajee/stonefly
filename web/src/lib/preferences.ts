/**
 * Display preferences, kept in this browser only.
 *
 * Text size scales the root font size, so every rem-based size follows: one control makes
 * the console readable on a wall display without a separate layout.
 *
 * public/preferences.js applies the stored values before the first paint, so it repeats
 * STORAGE_KEY and TEXT_SCALE. A unit test keeps the two in step.
 */

export const THEMES = ["system", "light", "dark"] as const;
export type Theme = (typeof THEMES)[number];

export const TEXT_SIZES = ["default", "large", "larger"] as const;
export type TextSize = (typeof TEXT_SIZES)[number];

export const TEXT_SCALE: Record<TextSize, string> = {
  default: "100%",
  large: "112.5%",
  larger: "125%",
};

export const STORAGE_KEY = "stonefly.preferences.v1";

export interface Preferences {
  theme: Theme;
  textSize: TextSize;
}

export const DEFAULT_PREFERENCES: Preferences = { theme: "system", textSize: "default" };

function isOneOf<T extends string>(values: readonly T[], value: unknown): value is T {
  return typeof value === "string" && (values as readonly string[]).includes(value);
}

/** Reads stored preferences. Anything missing, unknown or corrupt falls back to the default. */
export function parsePreferences(raw: string | null): Preferences {
  if (raw === null) {
    return DEFAULT_PREFERENCES;
  }
  let stored: unknown;
  try {
    stored = JSON.parse(raw);
  } catch {
    return DEFAULT_PREFERENCES;
  }
  if (typeof stored !== "object" || stored === null) {
    return DEFAULT_PREFERENCES;
  }
  const record = stored as Record<string, unknown>;
  return {
    theme: isOneOf(THEMES, record["theme"]) ? record["theme"] : DEFAULT_PREFERENCES.theme,
    textSize: isOneOf(TEXT_SIZES, record["textSize"])
      ? record["textSize"]
      : DEFAULT_PREFERENCES.textSize,
  };
}

/**
 * The browser's localStorage, or undefined when it is unavailable. Reading the
 * `window.localStorage` property itself throws a SecurityError when policy blocks storage
 * (site data disabled, some sandboxed frames), so access goes through here, never directly.
 */
export function browserStorage(): Storage | undefined {
  try {
    return window.localStorage;
  } catch {
    return undefined;
  }
}

/** Reads stored preferences. Missing or unusable storage gives the defaults. */
export function loadPreferences(storage: Storage | undefined): Preferences {
  if (storage === undefined) {
    return DEFAULT_PREFERENCES;
  }
  try {
    return parsePreferences(storage.getItem(STORAGE_KEY));
  } catch {
    // Storage can be disabled (private mode, quota, policy). The defaults still work.
    return DEFAULT_PREFERENCES;
  }
}

/** Persists preferences when storage is usable; otherwise they last for this page only. */
export function savePreferences(storage: Storage | undefined, preferences: Preferences): void {
  if (storage === undefined) {
    return;
  }
  try {
    storage.setItem(STORAGE_KEY, JSON.stringify(preferences));
  } catch {
    // Not persisted, still applied for this session.
  }
}

export function resolveDark(theme: Theme, systemPrefersDark: boolean): boolean {
  switch (theme) {
    case "dark":
      return true;
    case "light":
      return false;
    case "system":
      return systemPrefersDark;
  }
}

export function applyPreferences(
  root: HTMLElement,
  preferences: Preferences,
  systemPrefersDark: boolean,
): void {
  const dark = resolveDark(preferences.theme, systemPrefersDark);
  root.classList.toggle("dark", dark);
  root.style.colorScheme = dark ? "dark" : "light";
  root.style.fontSize = TEXT_SCALE[preferences.textSize];
}
