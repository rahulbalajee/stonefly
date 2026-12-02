import AxeBuilder from "@axe-core/playwright";
import type { Page } from "@playwright/test";
import type { FakeApi } from "../src/test/fake-api";
import { CONSOLE_PAGES, type ConsolePage, openPage, TEXT_SIZES } from "./console-pages";
import { expect, realApi, test } from "./fixtures";
import { productionCsp } from "./production-csp";

// The pages are seeded through the fake API.
test.skip(realApi, "needs the in-test fake API");

/** WCAG 2.0, 2.1 and 2.2 at levels A and AA, and axe's best practices. */
const RULES = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa", "best-practice"];

/** Any violation fails, whatever its impact, listed with the nodes it was found on. */
async function expectNoViolations(page: Page) {
  const results = await new AxeBuilder({ page }).withTags(RULES).analyze();
  const found = results.violations.map((v) => ({
    rule: v.id,
    impact: v.impact,
    help: v.help,
    nodes: v.nodes.map((n) => n.target.join(" ")),
  }));
  expect(found, JSON.stringify(found, null, 2)).toEqual([]);
}

// Every page in both themes, at the default text size and the largest: contrast is measured
// on what each theme paints, and the largest size folds the sidebar into the top bar.
for (const target of CONSOLE_PAGES) {
  for (const theme of ["light", "dark"] as const) {
    for (const textSize of TEXT_SIZES) {
      test(`axe finds nothing on ${target.name}, ${theme}, ${textSize} text`, async ({
        page,
        api,
      }) => {
        const response = await openPage(page, api, target, theme, textSize);
        // Under the production policy, or a style it would block could pass here unseen.
        expect(response?.headers()["content-security-policy"]).toBe(productionCsp());
        await expectNoViolations(page);
      });
    }
  }
}

function consolePage(name: string): ConsolePage {
  const found = CONSOLE_PAGES.find((p) => p.name === name);
  if (found === undefined) throw new Error(`no console page ${name}`);
  return found;
}

/** Waits out the live feed: no heartbeat for over 30 s, so every status is dimmed "as of". */
async function goStale(page: Page) {
  await page.clock.fastForward("00:31");
  await expect(page.getByText("Not live", { exact: true })).toBeVisible();
  await expect(page.locator("[data-not-live]").first()).toBeVisible();
}

/** What a settled page does not show: something opened over it, or the page gone out of date. */
const STATES: readonly {
  name: string;
  target: ConsolePage;
  reach: (page: Page, api: FakeApi) => Promise<void>;
}[] = [
  {
    name: "the Display menu open on overview",
    target: consolePage("overview"),
    reach: async (page) => {
      await page.getByRole("button", { name: "Display settings" }).click();
      await expect(page.getByRole("menuitemradio", { name: "Dark" })).toBeVisible();
    },
  },
  {
    name: "the delete confirmation open on stream",
    target: consolePage("stream"),
    reach: async (page) => {
      await page.getByRole("button", { name: "Delete", exact: true }).click();
      const dialog = page.getByRole("alertdialog");
      await expect(dialog).toBeVisible();
      // Settled: focus has moved into it.
      await expect
        .poll(() =>
          page.evaluate(() => document.activeElement?.closest("[role=alertdialog]") != null),
        )
        .toBe(true);
    },
  },
  { name: "overview not live", target: consolePage("overview"), reach: goStale },
  { name: "stream not live", target: consolePage("stream"), reach: goStale },
  {
    name: "agents after a failed read",
    target: consolePage("agents"),
    reach: async (page, api) => {
      // The read every 15 s fails, retries included: each row's liveness is the last read's.
      for (let i = 0; i < 3; i += 1) {
        api.failNext("GET", /^\/api\/v1\/agents$/, {
          status: 503,
          body: {
            type: "about:blank",
            title: "Error",
            status: 503,
            code: "unavailable",
            detail: "the database is failing over",
          },
        });
      }
      await page.clock.fastForward("00:16");
      // The two retries run on their own, a second or two apart.
      await expect(page.locator("[data-not-live]").first()).toBeVisible({ timeout: 10_000 });
    },
  },
];

for (const state of STATES) {
  for (const theme of ["light", "dark"] as const) {
    for (const textSize of TEXT_SIZES) {
      test(`axe finds nothing with ${state.name}, ${theme}, ${textSize} text`, async ({
        page,
        api,
      }) => {
        await openPage(page, api, state.target, theme, textSize);
        await state.reach(page, api);
        await expectNoViolations(page);
      });
    }
  }
}
