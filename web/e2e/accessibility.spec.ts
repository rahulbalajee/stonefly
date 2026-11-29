import AxeBuilder from "@axe-core/playwright";
import { CONSOLE_PAGES, openPage, TEXT_SIZES } from "./console-pages";
import { expect, realApi, test } from "./fixtures";
import { productionCsp } from "./production-csp";

// The pages are seeded through the fake API.
test.skip(realApi, "needs the in-test fake API");

/** WCAG 2.0, 2.1 and 2.2 at levels A and AA, and axe's best practices. */
const RULES = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa", "best-practice"];

// Every page in both themes, at the default text size and the largest: contrast is measured
// on what each theme paints, and the largest size folds the sidebar into the top bar. Any
// violation fails, whatever its impact.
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

        const results = await new AxeBuilder({ page }).withTags(RULES).analyze();
        const found = results.violations.map((v) => ({
          rule: v.id,
          impact: v.impact,
          help: v.help,
          nodes: v.nodes.map((n) => n.target.join(" ")),
        }));
        expect(found, JSON.stringify(found, null, 2)).toEqual([]);
      });
    }
  }
}
