import { test as base, expect } from "@playwright/test";

const realApi = process.env["STONEFLY_E2E_BASE_URL"] !== undefined;

const DEV_USER = {
  id: "01a207a3-912c-7465-9a1a-5b414ab296ea",
  tenant_id: "01a207a3-9111-7373-ae2c-b307d8157b77",
  email: "dev@stonefly.local",
  display_name: "Developer",
  role: "admin",
  permissions: ["view_monitoring", "manage_monitoring", "manage_alerting", "administer"],
  created_at: "2026-11-23T09:01:29.772254Z",
};

const test = base.extend<{ fakeApi: void; noBrowserErrors: void }>({
  // Without a real stack, answer the API in the test.
  fakeApi: [
    async ({ page }, use) => {
      if (!realApi) {
        await page.route("**/api/v1/me", (route) => route.fulfill({ json: DEV_USER }));
      }
      await use();
    },
    { auto: true },
  ],
  // Any script error or console error fails the test, including Content Security Policy
  // violations when running against the real web server.
  noBrowserErrors: [
    async ({ page }, use) => {
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      page.on("console", (message) => {
        if (message.type() === "error") errors.push(message.text());
      });
      await use();
      expect(errors, "errors in the browser").toEqual([]);
    },
    { auto: true },
  ],
});

test("the shell loads and shows the signed-in user", async ({ page }) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();
  await expect(page.getByTestId("user-name")).toHaveText("Developer");
  await expect(page.getByRole("heading", { name: "Signed in as Developer" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Overview" })).toHaveAttribute(
    "aria-current",
    "page",
  );
});

test("theme and text size apply at once and survive a reload", async ({ page }) => {
  await page.goto("/");
  const root = page.locator("html");

  await page.getByRole("button", { name: "Display settings" }).click();
  await page.getByRole("menuitemradio", { name: "Dark" }).click();
  await page.getByRole("menuitemradio", { name: "Larger" }).click();
  await expect(root).toHaveClass(/\bdark\b/);
  await expect(root).toHaveCSS("font-size", "20px");

  await page.reload();
  await expect(root).toHaveClass(/\bdark\b/);
  await expect(root).toHaveCSS("font-size", "20px");
});

test("an unknown address shows the not-found page inside the shell", async ({ page }) => {
  await page.goto("/no/such/page");
  await expect(page.getByRole("heading", { name: "Page not found" })).toBeVisible();
  await expect(page.getByRole("navigation", { name: "Main" })).toBeVisible();
});
