import { FAKE_EPOCH } from "../src/test/fake-api";
import { expect, realApi, test } from "./fixtures";

// These play the event stream and the agents' findings through the fake API.
test.skip(realApi, "needs the in-test fake API");

const STALLED = "playlist_stalled: no new segment for 24 s (4 s target duration)";

test("a status change arrives live on the overview and on the stream's page", async ({
  page,
  api,
  live,
}) => {
  const { endpoints } = api.addChannel("Example Sports 1", { tier: "premium" }, [
    { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
  ]);
  const primary = endpoints[0];
  if (primary === undefined) throw new Error("no endpoint");
  api.setStatus(primary.id, "up", "all checks pass");
  api.addChannel("Example News", {}, []);

  await page.goto("/");
  const streams = page.getByRole("table", { name: "Streams", exact: true });
  const row = streams.getByRole("row", { name: /Example Sports 1/ });
  await expect(row.getByRole("cell").first()).toHaveText("Up");
  await expect(page.getByText("Live", { exact: true })).toBeVisible();
  const attention = page.getByRole("region", { name: "Needs attention" });
  await expect(attention).toContainText("Example News");
  await expect(attention).not.toContainText("Example Sports 1");

  await live.send(api.setStatus(primary.id, "down", STALLED));
  await expect(row.getByRole("cell").first()).toHaveText("Down");
  await expect(row).toContainText(`primary: ${STALLED}`);
  const counts = page.getByRole("group", { name: "Filter by status" });
  await expect(counts.getByRole("button", { name: "Down 1" })).toBeVisible();
  await expect(counts.getByRole("button", { name: "Up 0" })).toBeVisible();
  await expect(page.getByRole("status", { name: "Status changes" })).toHaveText(
    "Example Sports 1 is now down.",
  );
  // Pinned above the list, worst first, once the section reads the stream it did not hold.
  await expect(
    attention.getByRole("table", { name: "Streams that need attention" }).getByRole("link"),
  ).toHaveText(["Example Sports 1", "Example News"]);

  await row.getByRole("link", { name: "Example Sports 1" }).click();
  const status = page.getByRole("region", { name: "Status", exact: true });
  await expect(status).toContainText("Down");
  await expect(
    page.getByRole("table", { name: "Endpoints" }).getByRole("row", { name: /primary/ }),
  ).toContainText("Down");

  await live.send(api.setStatus(primary.id, "up", "all checks pass"));
  await expect(status).toContainText("Up");
  await expect(
    page
      .getByRole("list", { name: /Status changes of primary/ })
      .getByRole("listitem")
      .first(),
  ).toContainText("all checks pass");
});

test("the page warns when live updates stop, and stops warning when they resume", async ({
  page,
  api,
  live,
}) => {
  // The page's clock starts where the fake API's does, so the times shown match its data.
  // Liveness never depends on today's date: `ready` and the heartbeats both come from the
  // fake's clock.
  await page.clock.install({ time: FAKE_EPOCH });
  const { endpoints } = api.addChannel("Example Sports 1", {}, [
    { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
  ]);
  const primary = endpoints[0];
  if (primary === undefined) throw new Error("no endpoint");
  api.setStatus(primary.id, "up", "all checks pass");
  await page.goto("/");
  await expect(page.getByText("Live", { exact: true })).toBeVisible();
  const banner = page.getByRole("status", { name: "Live updates" });
  await expect(banner).toBeEmpty();
  const attention = page.getByRole("region", { name: "Needs attention" });
  await expect(attention).toContainText("Every stream is up.");
  await expect(attention).not.toContainText("as of");

  // Heartbeats come every 15 s; none for over 30 s means what is shown may be out of date.
  await page.clock.fastForward("00:31");
  await expect(banner).toContainText("Live updates have stopped");
  await expect(page.getByText("Not live", { exact: true })).toBeVisible();
  // The all-clear is from before the stream stopped: dimmed, and says so in words.
  await expect(attention.locator("[data-not-live]")).toContainText("Every stream is up.");
  await expect(attention).toContainText(/as of \d/);

  await live.send(api.heartbeat());
  await expect(banner).toBeEmpty();
  await expect(page.getByText("Live", { exact: true })).toBeVisible();
  await expect(attention).not.toContainText("as of");
});

test("a day of minutes fits the timeline, newest minute included", async ({ page, api }) => {
  const { channel, endpoints } = api.addChannel("Example Sports 1", {}, [
    { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
  ]);
  const primary = endpoints[0];
  if (primary === undefined) throw new Error("no endpoint");
  api.setStatus(primary.id, "down", STALLED, { strip: new Array(60).fill("down") });

  await page.goto(`/streams/${channel.id}?endpoint=${primary.id}&resolution=minute`);
  const bar = page.getByRole("region", { name: "History" }).getByRole("img");
  await expect(bar).toHaveAccessibleName(/^60 minutes with reads/);
  // 1440 slots in a bar under 1440 px wide: the newest, at the right, must still be inside it.
  const box = await bar.boundingBox();
  const newest = await bar.locator('[data-status="down"]').last().boundingBox();
  expect(box).not.toBeNull();
  expect(newest).not.toBeNull();
  if (box === null || newest === null) return;
  expect(newest.x + newest.width).toBeLessThanOrEqual(box.x + box.width + 0.5);
  expect(newest.width).toBeGreaterThan(0);
});

test("Test reads the URL before saving and shows the ladder; saving opens the stream", async ({
  page,
  api,
}) => {
  await page.goto("/streams/new");
  await page.getByRole("textbox", { name: "Stream name" }).fill("Example Sports 1");
  const first = page.getByRole("group", { name: "Endpoint 1" });
  await first
    .getByRole("textbox", { name: "URL", exact: true })
    .fill("https://cdn.example.com/live/master.m3u8");
  await first.getByRole("button", { name: "Test this URL" }).click();

  await expect(first.getByRole("status")).toHaveText("Test passed: a live ladder of 3 renditions.");
  await expect(first.getByRole("table", { name: "Ladder" }).getByRole("rowheader")).toHaveText([
    "1080p/index.m3u8",
    "720p/index.m3u8",
    "360p/index.m3u8",
  ]);
  await expect(first.getByText("Yes: live-edge lag can be measured")).toBeVisible();
  expect(api.channels.size).toBe(0);

  await page.getByRole("button", { name: "Add stream" }).click();
  await expect(page.getByRole("heading", { level: 1, name: "Example Sports 1" })).toBeVisible();
  expect(api.channels.size).toBe(1);
});

test("Settings lists the agents, and filters them by liveness", async ({ page, api }) => {
  api.addAgent("probe-eu-1", "eu-west-1", { assigned: 42 });
  api.addAgent("probe-us-1", "us-east-1", { assigned: 38, clockOffsetMs: -1_850 });
  api.addAgent("probe-eu-old", "eu-west-1", { live: false, secondsAgo: 3_600 });

  await page.goto("/settings");
  await page
    .getByRole("navigation", { name: "Settings" })
    .getByRole("link", { name: "Agents" })
    .click();
  const table = page.getByRole("table", { name: "Agents" });
  await expect(table.getByRole("rowheader")).toHaveCount(3);
  await expect(table.getByRole("row", { name: /probe-us-1/ })).toContainText("1.9 s behind");

  await page.getByRole("button", { name: "Not live" }).click();
  await expect(page).toHaveURL(/[?&]live=false/);
  await expect(table.getByRole("rowheader")).toHaveCount(1);
  await expect(table.getByRole("row", { name: /probe-eu-old/ })).toContainText("Not seen lately");
});
