import { test as base, expect } from "@playwright/test";
import { FakeApi } from "../src/test/fake-api";

/** Set when the tests run against a deployed stack instead of the in-test fake API. */
export const realApi = process.env["STONEFLY_E2E_BASE_URL"] !== undefined;

const FAILED_RESOURCE = "Failed to load resource: the server responded with a status of";

interface Fixtures {
  /** The fake API behind the page, to seed data and play another operator's changes. */
  api: FakeApi;
  noBrowserErrors: undefined;
}

export const test = base.extend<Fixtures>({
  // Without a real stack, answer every API call in the test, with the same fake the
  // component tests use. A request it has no answer for fails the test.
  api: [
    async ({ page }, use) => {
      const fake = new FakeApi();
      if (!realApi) {
        await page.route("**/api/v1/**", async (route) => {
          const request = route.request();
          const text = request.postData();
          const answer = fake.handle({
            method: request.method(),
            url: request.url(),
            body: text === null || text === "" ? undefined : JSON.parse(text),
          });
          await route.fulfill({
            status: answer.status,
            ...(answer.body === undefined
              ? {}
              : {
                  contentType:
                    answer.status >= 400 ? "application/problem+json" : "application/json",
                  body: JSON.stringify(answer.body),
                }),
          });
        });
      }
      await use(fake);
      expect(fake.unhandled, "API requests the fake API could not answer").toEqual([]);
    },
    { auto: true },
  ],
  // Any script error or console error fails the test, including Content Security Policy
  // violations when running against the real web server. The browser logs every 4xx answer
  // as a console error; against the fake those are the answers a test asked for (a refused
  // field, a version conflict), and any request the fake could not answer fails above.
  noBrowserErrors: [
    async ({ page }, use) => {
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      page.on("console", (message) => {
        const expected =
          !realApi &&
          message.text().startsWith(FAILED_RESOURCE) &&
          new URL(message.location().url, "http://x").pathname.startsWith("/api/v1/");
        if (message.type() === "error" && !expected) errors.push(message.text());
      });
      await use(undefined);
      expect(errors, "errors in the browser").toEqual([]);
    },
    { auto: true },
  ],
});

export { expect };
