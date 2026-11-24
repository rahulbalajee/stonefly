import { expect, test } from "./fixtures";

test("the shell loads and shows the signed-in user", async ({ page }) => {
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();
  await expect(page.getByTestId("user-name")).toHaveText("Developer");
  await expect(page.getByRole("heading", { name: "Streams" })).toBeVisible();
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
