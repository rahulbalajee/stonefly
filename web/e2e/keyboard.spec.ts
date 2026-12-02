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

// Every page with Tab alone from the top, and with Shift+Tab alone from the last control, in
// the sidebar layout (16 px) and in the top bar the sidebar folds into at the largest text size
// (20 px). Going back, the browser scrolls each stop in from above, where the top bar is. Each
// stop must show a focus outline and sit clear of the top bar, and every control on the page
// must be reached. The outline's contrast in both themes is measured in src/styles.test.ts.
for (const target of CONSOLE_PAGES) {
  for (const textSize of TEXT_SIZES) {
    for (const key of ["Tab", "Shift+Tab"] as const) {
      test(`${key} reaches every control on ${target.name} with its focus shown, ${textSize} text`, async ({
        page,
        api,
      }) => {
        await openPage(page, api, target, "light", textSize);
        const expected = await markControls(page);
        if (key === "Shift+Tab") {
          await page.locator(`[data-walk="${expected.length}"]`).focus();
        }
        const stops = await walk(page, key, expected.length + 20);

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
          "controls the walk never reached",
        ).toEqual([]);
        expect(stops.length).toBeGreaterThan(5);
      });
    }
  }
}

const overview = CONSOLE_PAGES.find((p) => p.name === "overview");

// The first Tab stop skips the navigation: focus moves to the page's content, which shows from
// its top below the top bar, and the next Tab goes on inside it.
for (const textSize of TEXT_SIZES) {
  test(`the skip link moves focus to the page's content, ${textSize} text`, async ({
    page,
    api,
  }) => {
    if (overview === undefined) throw new Error("no overview page");
    await openPage(page, api, overview, "light", textSize);
    await page.keyboard.press("Tab");
    await expect(page.getByRole("link", { name: "Skip to content" })).toBeFocused();
    await page.keyboard.press("Enter");

    const main = page.getByRole("main");
    await expect(main).toBeFocused();
    const heading = page.getByRole("heading", { level: 1 });
    expect(await coveredByBar(page, "h1"), "the page's heading under the top bar").toBe(false);
    await expect(heading).toBeInViewport();
    await page.keyboard.press("Tab");
    expect(
      await page.evaluate(() => document.querySelector("main")?.contains(document.activeElement)),
      "the next Tab stays in the page's content",
    ).toBe(true);
  });

  test(`Streams in the navigation opens the list clear of the top bar, ${textSize} text`, async ({
    page,
    api,
  }) => {
    if (overview === undefined) throw new Error("no overview page");
    await openPage(page, api, overview, "light", textSize);
    const nav = page.getByRole("navigation", { name: "Main" });
    await nav.getByRole("link", { name: "Streams" }).press("Enter");
    await expect(page).toHaveURL(/#streams$/);
    await expect(page.getByRole("heading", { name: "Streams", exact: true })).toBeInViewport();
    await expect
      .poll(() => coveredByBar(page, "#streams"), { message: "the list's top under the top bar" })
      .toBe(false);
  });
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

/** Whether the element `selector` finds starts under the sticky top bar (never in the sidebar). */
async function coveredByBar(page: Page, selector: string): Promise<boolean> {
  return page.evaluate((target) => {
    const el = document.querySelector(target);
    const bar = document.querySelector("header");
    if (el === null || bar === null) throw new Error(`no ${target} or header`);
    const edge = bar.getBoundingClientRect();
    // Only a bar across the top of the viewport covers anything.
    if (edge.top > 0 || edge.width < window.innerWidth - 1) return false;
    return el.getBoundingClientRect().top < edge.bottom - 1;
  }, selector);
}

/**
 * Records the focused control (when one is), then presses `key` until focus leaves the page or
 * comes back round, recording each stop.
 */
async function walk(page: Page, key: "Tab" | "Shift+Tab", limit: number): Promise<Stop[]> {
  const stops: Stop[] = [];
  const first = await focused(page);
  if (first !== null) stops.push(first);
  for (let i = 0; i < limit; i += 1) {
    await page.keyboard.press(key);
    const stop = await focused(page);
    if (stop === null || stop.key === stops[0]?.key) break;
    stops.push(stop);
  }
  return stops;
}

/** The focused control as a stop, or null when focus is on no control. */
async function focused(page: Page): Promise<Stop | null> {
  return page.evaluate((): Stop | null => {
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
}
