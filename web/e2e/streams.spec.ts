import { FULL_PROFILE_ID, STANDARD_PROFILE_ID } from "../src/test/fake-api";
import { expect, realApi, test } from "./fixtures";

// These drive the fake API's state (another operator's save, a refused field), so they run
// against the fake only.
test.skip(realApi, "needs the in-test fake API");

test("a stream with two endpoints is added in one form and opens on its page", async ({
  page,
  api,
}) => {
  const profile = api.addAuthProfile("Example CDN token", ["*.example.net"]);
  await page.goto("/");
  await page.getByRole("link", { name: "Add stream" }).first().click();
  await expect(page.getByRole("heading", { level: 1, name: "Add stream" })).toBeVisible();

  await page.getByRole("textbox", { name: "Stream name" }).fill("Example Sports 1");
  await page.getByRole("button", { name: "Add label" }).click();
  await page.getByRole("textbox", { name: "Label 1 key" }).fill("customer");
  await page.getByRole("textbox", { name: "Label 1 value" }).fill("Example Sports");

  const first = page.getByRole("group", { name: "Endpoint 1" });
  await expect(first.getByRole("textbox", { name: "Name", exact: true })).toHaveValue("primary");
  await first
    .getByRole("textbox", { name: "URL", exact: true })
    .fill("https://origin.example.com/live/master.m3u8");
  await expect(first.getByRole("combobox", { name: "Probe profile" })).toHaveValue(
    STANDARD_PROFILE_ID,
  );

  await page.getByRole("button", { name: "Add endpoint" }).click();
  const second = page.getByRole("group", { name: "Endpoint 2" });
  await expect(second.getByRole("textbox", { name: "Name", exact: true })).toBeFocused();
  await second.getByRole("textbox", { name: "Name", exact: true }).fill("cdn-b");
  await second
    .getByRole("textbox", { name: "URL", exact: true })
    .fill("https://cdn.example.net/live/master.m3u8");
  await second
    .getByRole("combobox", { name: "Auth profile" })
    .selectOption({ label: profile.name });
  await second.getByRole("combobox", { name: "Probe profile" }).selectOption({ label: "Full" });

  await page.getByRole("button", { name: "Add stream" }).click();

  await expect(page.getByRole("heading", { level: 1, name: "Example Sports 1" })).toBeVisible();
  const channel = [...api.channels.values()][0];
  await expect(page).toHaveURL(`/streams/${channel?.id}`);
  const endpoints = page.getByRole("table", { name: "Endpoints" });
  await expect(endpoints.getByRole("rowheader")).toHaveText(["primary", "cdn-b"]);
  await expect(endpoints.getByRole("cell", { name: profile.name })).toBeVisible();
  await expect(page.getByText("customer=Example Sports")).toBeVisible();

  const stored = [...api.endpoints.values()];
  expect(stored.map((e) => [e.name, e.auth_profile_id, e.probe_profile_id])).toEqual([
    ["primary", null, STANDARD_PROFILE_ID],
    ["cdn-b", profile.id, FULL_PROFILE_ID],
  ]);
});

test("a field the server refuses is marked on that field, in the right endpoint", async ({
  page,
  api,
}) => {
  await page.goto("/streams/new");
  await page.getByRole("textbox", { name: "Stream name" }).fill("Example Sports 1");
  const first = page.getByRole("group", { name: "Endpoint 1" });
  await first
    .getByRole("textbox", { name: "URL", exact: true })
    .fill("https://origin.example.com/live/master.m3u8");
  await page.getByRole("button", { name: "Add endpoint" }).click();
  const second = page.getByRole("group", { name: "Endpoint 2" });
  await second.getByRole("textbox", { name: "Name", exact: true }).fill("cdn-b");
  // User info in a URL is a credential in the wrong place; the API refuses it with a 422.
  await second
    .getByRole("textbox", { name: "URL", exact: true })
    .fill("https://viewer:synthetic@cdn.example.com/live/master.m3u8");
  await page.getByRole("button", { name: "Add stream" }).click();

  const summary = page.getByRole("alert");
  await expect(summary).toContainText(
    "Endpoint 2 URL: must not carry a user name or password; put credentials in an auth profile",
  );
  await expect(summary).toBeFocused();
  const badUrl = second.getByRole("textbox", { name: "URL", exact: true });
  await expect(badUrl).toHaveAttribute("aria-invalid", "true");
  await expect(badUrl).toHaveAccessibleDescription(/must not carry a user name or password/);
  await expect(first.getByRole("textbox", { name: "URL", exact: true })).not.toHaveAttribute(
    "aria-invalid",
  );

  // The summary entry takes the keyboard to the field; fixing it saves.
  await summary.getByRole("link", { name: /Endpoint 2 URL/ }).click();
  await expect(badUrl).toBeFocused();
  await badUrl.fill("https://cdn.example.com/live/master.m3u8");
  await page.getByRole("button", { name: "Add stream" }).click();
  await expect(page.getByRole("heading", { level: 1, name: "Example Sports 1" })).toBeVisible();
  expect(api.channels.size).toBe(1);
});

test("a version conflict on save is shown and the edit is saved over the latest version", async ({
  page,
  api,
}) => {
  const { channel } = api.addChannel("Example Sports 1", { tier: "premium" }, [
    { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
  ]);
  await page.goto(`/streams/${channel.id}`);
  await page.getByRole("link", { name: "Edit" }).click();

  const name = page.getByRole("textbox", { name: "Stream name" });
  await name.fill("Example Sports One");
  // Another operator saves a label while this form is open.
  api.editChannel(channel.id, { labels: { tier: "premium", region: "eu" } });
  await page.getByRole("button", { name: "Save changes" }).click();

  const notice = page.getByRole("alert");
  await expect(notice).toContainText("Someone else changed this while you were editing");
  await expect(notice).toBeFocused();
  await expect(page).toHaveURL(`/streams/${channel.id}/edit`);

  await notice.getByRole("button", { name: "Load theirs, keep my edits" }).click();
  await expect(
    page.getByRole("status").filter({ hasText: "Loaded the latest version" }),
  ).toBeVisible();
  await expect(name).toHaveValue("Example Sports One");
  await expect(page.getByRole("textbox", { name: "Label 2 key" })).toHaveValue("region");

  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByRole("heading", { level: 1, name: "Example Sports One" })).toBeVisible();
  await expect(page.getByText("region=eu")).toBeVisible();
  expect(api.channels.get(channel.id)).toMatchObject({
    name: "Example Sports One",
    labels: { tier: "premium", region: "eu" },
  });
});
