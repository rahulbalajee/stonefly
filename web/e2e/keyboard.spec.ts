import type { Page } from "@playwright/test";
import { CONSOLE_PAGES, openPage, TEXT_SIZES } from "./console-pages";
import { expect, realApi, test } from "./fixtures";

// The pages are seeded through the fake API.
test.skip(realApi, "needs the in-test fake API");

interface Stop {
  /** The control's mark from `markControls`, or `?TAG` for a control it did not expect. */
  key: string;
  label: string;
  /** Drawn with an outline a reader can see: 2 px or more, of a colour that is not clear. */
  ring: boolean;
  /** Under the sticky top bar, where the reader cannot see it. */
  covered: boolean;
}

// Every page from the top with Tab alone, in the sidebar layout (16 px) and in the top bar the
// sidebar folds into at the largest text size (20 px). Each stop must show a focus outline and
// sit clear of the top bar, and every control on the page must be reached. The outline's
// contrast in both themes is measured in src/styles.test.ts.
for (const target of CONSOLE_PAGES) {
  for (const textSize of TEXT_SIZES) {
    test(`Tab reaches every control on ${target.name} with its focus shown, ${textSize} text`, async ({
      page,
      api,
    }) => {
      await openPage(page, api, target, "light", textSize);
      const expected = await markControls(page);
      const stops = await walk(page, expected.length + 20);

      expect(
        stops.filter((s) => !s.ring).map((s) => s.label),
        "focused controls with no visible focus indicator",
      ).toEqual([]);
      expect(
        stops.filter((s) => s.covered).map((s) => s.label),
        "focused controls under the top bar",
      ).toEqual([]);
      const reached = new Set(stops.map((s) => s.key));
      expect(
        expected.filter((c) => !reached.has(c.key)).map((c) => c.label),
        "controls Tab never reached",
      ).toEqual([]);
      expect(stops.length).toBeGreaterThan(5);
    });
  }
}

/**
 * Marks every control a keyboard reader should reach (shown, enabled, not inert, not taken out
 * of the Tab order) and returns them in document order.
 */
async function markControls(page: Page): Promise<{ key: string; label: string }[]> {
  return page.evaluate(() => {
    const candidates = document.querySelectorAll<HTMLElement>(
      "a[href], button, input:not([type=hidden]), select, textarea, summary, [tabindex]",
    );
    const controls: { key: string; label: string }[] = [];
    for (const el of candidates) {
      const style = getComputedStyle(el);
      const box = el.getBoundingClientRect();
      const skipped =
        el.matches(":disabled, [tabindex='-1']") ||
        style.visibility === "hidden" ||
        style.display === "none" ||
        (box.width === 0 && box.height === 0) ||
        el.closest("[inert], [aria-hidden='true']") !== null ||
        // Inside a closed disclosure: reached once it opens, not before.
        (el.tagName !== "SUMMARY" && el.closest("details:not([open])") !== null) ||
        // A radio group is one Tab stop, its checked radio.
        (el instanceof HTMLInputElement && el.type === "radio" && !el.checked);
      if (skipped) continue;
      const key = String(controls.length + 1);
      el.dataset["walk"] = key;
      const label = el.getAttribute("aria-label") ?? el.textContent ?? el.tagName;
      controls.push({ key, label: `${el.tagName} ${label.trim().slice(0, 50)}` });
    }
    return controls;
  });
}

/** Presses Tab until focus leaves the page or comes back round, and records each stop. */
async function walk(page: Page, limit: number): Promise<Stop[]> {
  const stops: Stop[] = [];
  for (let i = 0; i < limit; i += 1) {
    await page.keyboard.press("Tab");
    const stop = await page.evaluate((): Stop | null => {
      const el = document.activeElement;
      if (!(el instanceof HTMLElement) || el === document.body) return null;
      const style = getComputedStyle(el);
      const clear = /^(transparent|rgba\(.*,\s*0\))$/.test(style.outlineColor);
      const ring =
        style.outlineStyle !== "none" && Number.parseFloat(style.outlineWidth) >= 2 && !clear;
      let covered = false;
      const bar = document.querySelector("header");
      if (bar !== null && !bar.contains(el) && style.position !== "fixed") {
        // Only a bar across the top of the viewport covers anything; a fixed control (the
        // skip link) is drawn above it.
        const edge = bar.getBoundingClientRect();
        if (edge.top <= 0 && edge.width >= window.innerWidth - 1) {
          covered = el.getBoundingClientRect().top < edge.bottom - 1;
        }
      }
      const label = el.getAttribute("aria-label") ?? el.textContent ?? el.tagName;
      return {
        key: el.dataset["walk"] ?? `?${el.tagName}`,
        label: `${el.tagName} ${label.trim().slice(0, 50)}`,
        ring,
        covered,
      };
    });
    if (stop === null || stop.key === stops[0]?.key) break;
    stops.push(stop);
  }
  return stops;
}
