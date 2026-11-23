// Applies stored display preferences before the first paint, so a dark or large-text console
// does not flash light or small on load. Loaded as a blocking external script so the Content
// Security Policy can forbid inline scripts.
//
// Mirrors STORAGE_KEY and TEXT_SCALE in src/lib/preferences.ts (a unit test checks both).
(() => {
  const STORAGE_KEY = "stonefly.preferences.v1";
  const TEXT_SCALE = { default: "100%", large: "112.5%", larger: "125%" };
  let stored = {};
  try {
    stored = JSON.parse(window.localStorage.getItem(STORAGE_KEY) || "{}") || {};
  } catch {
    stored = {};
  }
  const theme = stored.theme === "light" || stored.theme === "dark" ? stored.theme : "system";
  const dark =
    theme === "dark" ||
    (theme === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
  const root = document.documentElement;
  root.classList.toggle("dark", dark);
  root.style.colorScheme = dark ? "dark" : "light";
  root.style.fontSize = TEXT_SCALE[stored.textSize] || TEXT_SCALE.default;
})();
