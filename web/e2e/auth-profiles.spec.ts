import type { Page } from "@playwright/test";
import { expect, realApi, test } from "./fixtures";

test.skip(realApi, "needs the in-test fake API");

const SECRET_HEADER = "synthetic-header-secret-7f3a";
const SECRET_COOKIE = "synthetic-cookie-secret-c4d0";
const SECRET_BEARER = "synthetic-bearer-secret-91c2";
const SECRETS = [SECRET_HEADER, SECRET_COOKIE, SECRET_BEARER];

/** Every secret the page holds anywhere: its markup, its text, or a control's live value. */
async function secretsOnPage(page: Page): Promise<string[]> {
  const html = await page.content();
  const values = await page.evaluate(() =>
    [...document.querySelectorAll("input, textarea, select")].map(
      (control) => (control as HTMLInputElement).value,
    ),
  );
  // biome-ignore lint/performance/useDomNodeTextContent: Playwright's innerText is the text as rendered on screen, which is what this checks; the markup check covers the rest.
  const text = await page.locator("body").innerText();
  return SECRETS.filter(
    (secret) =>
      html.includes(secret) || text.includes(secret) || values.some((v) => v.includes(secret)),
  );
}

test("an auth profile's secrets are sent once and never appear again", async ({ page, api }) => {
  await page.goto("/");
  await page
    .getByRole("navigation", { name: "Main" })
    .getByRole("link", { name: "Settings" })
    .click();
  await expect(page).toHaveURL("/settings/auth-profiles");
  await page.getByRole("link", { name: "Add auth profile" }).click();

  await page.getByRole("textbox", { name: "Name", exact: true }).fill("Example CDN token");
  await page.getByRole("textbox", { name: "Host 1" }).fill("*.example.com");
  await page.getByRole("textbox", { name: "Header 1 name" }).fill("X-Token");
  const header = page.getByLabel("Header 1 value", { exact: true });
  await expect(header).toHaveAttribute("type", "password");
  await header.fill(SECRET_HEADER);
  await page.getByRole("button", { name: "Add cookie" }).click();
  await page.getByRole("textbox", { name: "Cookie 1 name" }).fill("session");
  await page.getByLabel("Cookie 1 value", { exact: true }).fill(SECRET_COOKIE);
  await page.getByLabel("Bearer token", { exact: true }).fill(SECRET_BEARER);
  await page.getByRole("button", { name: "Add auth profile" }).click();

  // The profile opens and names what it sends, never a value.
  await expect(page.getByRole("heading", { level: 2, name: "Example CDN token" })).toBeVisible();
  await expect(
    page.getByText("Every request sends header x-token, cookie session, a bearer token."),
  ).toBeVisible();
  const profile = [...api.authProfiles.values()][0];
  await expect(page).toHaveURL(`/settings/auth-profiles/${profile?.id}`);
  expect(api.storedSecrets.get(profile?.id ?? "")).toEqual({
    kind: "static",
    headers: { "X-Token": SECRET_HEADER },
    query_parameters: {},
    cookies: { session: SECRET_COOKIE },
    bearer_token: SECRET_BEARER,
  });
  expect(await secretsOnPage(page)).toEqual([]);

  // Not after a reload either, nor when the credential is about to be replaced.
  await page.reload();
  await expect(page.getByRole("heading", { level: 2, name: "Example CDN token" })).toBeVisible();
  expect(await secretsOnPage(page)).toEqual([]);
  await page.getByRole("button", { name: "Replace credential" }).click();
  await expect(page.getByRole("textbox", { name: "Header 1 name" })).toHaveValue("x-token");
  await expect(page.getByLabel("Header 1 value", { exact: true })).toHaveValue("");
  expect(await secretsOnPage(page)).toEqual([]);

  // Nor in the list, nor in any answer the API gave the page.
  await page
    .getByRole("navigation", { name: "Breadcrumb" })
    .getByRole("link", { name: "Auth profiles" })
    .click();
  await expect(page.getByRole("table", { name: "Auth profiles" })).toBeVisible();
  expect(await secretsOnPage(page)).toEqual([]);
  for (const request of api.requests.filter((r) => r.method === "GET")) {
    const answer = JSON.stringify(api.handle({ ...request }).body);
    for (const secret of SECRETS) expect(answer).not.toContain(secret);
  }
});
