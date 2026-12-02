import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import type { Status } from "@/api/client";
import { monitoringKeys } from "@/api/monitoring";
import { ATTENTION_CAP } from "@/api/status";
import { ANNOUNCE_AFTER_MS } from "@/components/status-announcer";
import { listen } from "@/test/announcements";
import { FakeApi, fetchHandler } from "@/test/fake-api";
import { renderApp } from "@/test/render";

function render(fake: FakeApi, path = "/") {
  return renderApp(fetchHandler(fake), path);
}

/** A strip of the last hour: `head` minutes of one status, then `tail` of another. */
function strip(head: Status, tail: Status, tailMinutes: number): Status[] {
  return Array.from({ length: 60 }, (_, i) => (i < 60 - tailMinutes ? head : tail));
}

function seed() {
  const fake = new FakeApi();
  const sports = fake.addChannel("Example Sports 1", { tier: "premium" }, [
    { name: "primary", url: "https://origin.example.com/sports/master.m3u8" },
    { name: "cdn-b", url: "https://cdn.example.net/sports/master.m3u8" },
  ]);
  const news = fake.addChannel("Example News", {}, [
    { name: "primary", url: "https://origin.example.com/news/master.m3u8" },
  ]);
  const [primary, cdnB] = sports.endpoints;
  const [newsPrimary] = news.endpoints;
  if (primary === undefined || cdnB === undefined || newsPrimary === undefined) throw new Error();
  fake.setStatus(primary.id, "up", "all checks pass", {
    strip: strip("up", "up", 0),
    lagMs: 8_200,
    speedRatio: 0.31,
  });
  fake.setStatus(cdnB.id, "degraded", "segment_slow: downloads take 1.4x their duration", {
    strip: strip("up", "degraded", 4),
    lagMs: 12_400,
    speedRatio: 1.4,
  });
  fake.setStatus(newsPrimary.id, "up", "all checks pass", { strip: strip("up", "up", 0) });
  return { fake, sports, news, primary, cdnB, newsPrimary };
}

function rowOf(name: string): HTMLElement {
  const streams = screen.getByRole("table", { name: "Streams" });
  const link = within(streams).getByRole("link", { name });
  const row = link.closest("tr");
  if (row === null) throw new Error(`no row for ${name}`);
  return row;
}

/** The streams the section pinned above the list holds, in its order. */
function needingAttention(): string[] {
  const table = screen.getByRole("table", { name: "Streams that need attention" });
  return within(table)
    .getAllByRole("link")
    .map((link) => link.textContent ?? "");
}

/** The sticky app header, the one around the main navigation. */
function appHeader(): HTMLElement {
  const header = screen.getByRole("navigation", { name: "Main" }).closest("header");
  if (header === null) throw new Error("no app header");
  return header;
}

describe("the overview", () => {
  it("shows each stream's status, why, its last hour, live-edge lag and speed", async () => {
    const { fake } = seed();
    render(fake);

    await screen.findByRole("table", { name: "Streams" });
    const row = rowOf("Example Sports 1");
    const cells = within(row).getAllByRole("cell");
    expect(cells.map((c) => c.textContent)).toEqual([
      "Degraded",
      "Example Sports 1tier=premium",
      "cdn-b: segment_slow: downloads take 1.4x their duration1 of 2 endpoints up",
      "cdn-b",
      "12.4 s",
      "1.40x",
    ]);
    // The stream's strip is its worst endpoint's, the one its reason names; the newest
    // minutes are open.
    const hour = within(row).getByRole("img");
    expect(hour).toHaveAccessibleName(
      "Last 60 minutes, oldest first: up for 56 min, degraded for 4 min. The last 5 min are still counting.",
    );
    expect(hour.querySelectorAll("[data-provisional]")).toHaveLength(5);
    // A degraded minute is taller than an up one: its shape says it, not only its colour.
    const height = (status: string) =>
      Number.parseFloat(
        (hour.querySelector(`[data-status="${status}"]`) as HTMLElement).style.height,
      );
    expect(height("degraded")).toBeGreaterThan(height("up"));
    // The legend gives the key to the shapes in words.
    expect(screen.getByText(/Taller is worse/)).toBeVisible();
    // A measure the endpoint has not got reads as the strip's legend says it: no data.
    expect(within(rowOf("Example News")).getAllByRole("cell")[4]).toHaveTextContent(/^No data$/);
    // One endpoint: nothing to say which, and nothing disagrees.
    expect(within(rowOf("Example News")).getAllByRole("cell")[3]).toHaveTextContent(/^$/);
    expect(within(rowOf("Example News")).getAllByRole("cell")[2]).toHaveTextContent(
      /^primary: all checks pass$/,
    );
  });

  it("takes a stream's strip, lag and speed from its worst endpoint, not the largest of each", async () => {
    const fake = new FakeApi();
    const { endpoints } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/sports/master.m3u8" },
      { name: "backup", url: "https://backup.example.com/sports/master.m3u8" },
    ]);
    const [primary, backup] = endpoints;
    if (primary === undefined || backup === undefined) throw new Error();
    fake.setStatus(primary.id, "down", "manifest_unreachable: 404", {
      strip: strip("up", "down", 3),
      lagMs: 2_000,
      speedRatio: 0.2,
    });
    // Healthy, yet slower and further behind: the largest values, from the wrong endpoint.
    fake.setStatus(backup.id, "up", "all checks pass", {
      strip: strip("up", "up", 0),
      lagMs: 30_000,
      speedRatio: 1.5,
    });
    render(fake);
    await screen.findByRole("table", { name: "Streams" });
    const cells = within(rowOf("Example Sports 1")).getAllByRole("cell");
    expect(cells[3]).toHaveTextContent("primary");
    expect(within(cells[3] as HTMLElement).getByRole("img")).toHaveAccessibleName(
      /up for 57 min, down for 3 min/,
    );
    expect(cells[4]).toHaveTextContent("2.0 s");
    expect(cells[5]).toHaveTextContent("0.20x");
  });

  it("says when an Up stream has an endpoint nobody can see", async () => {
    const fake = new FakeApi();
    const { endpoints } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/sports/master.m3u8" },
      { name: "backup", url: "https://backup.example.com/sports/master.m3u8" },
      { name: "cdn-c", url: "https://cdn.example.net/sports/master.m3u8" },
      { name: "spare", url: "https://spare.example.net/sports/master.m3u8" },
    ]);
    const [primary, backup, , spare] = endpoints;
    if (primary === undefined || backup === undefined || spare === undefined) throw new Error();
    fake.setStatus(primary.id, "up", "all checks pass");
    fake.setStatus(backup.id, "up", "all checks pass");
    // cdn-c has no report: its agent died. The spare is paused on purpose, so it does not count.
    fake.editEndpoint(spare.id, { enabled: false });
    render(fake);
    await screen.findByRole("table", { name: "Streams" });
    const cells = within(rowOf("Example Sports 1")).getAllByRole("cell");
    expect(cells[0]).toHaveTextContent("Up");
    expect(cells[2]).toHaveTextContent("1 of 3 endpoints unknown");
  });

  it("counts streams by status, and filters by status through the address", async () => {
    const { fake } = seed();
    const { router } = render(fake);
    await screen.findByRole("table", { name: "Streams" });

    const filter = screen.getByRole("group", { name: "Filter by status" });
    expect(within(filter).getByRole("button", { name: "All 2" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
    const beforeClick = fake.requests.length;
    await userEvent.click(within(filter).getByRole("button", { name: "Degraded 1" }));

    await waitFor(() => expect(router.state.location.search).toEqual({ status: "degraded" }));
    const streams = screen.getByRole("table", { name: "Streams" });
    await waitFor(() =>
      expect(within(streams).queryByRole("link", { name: "Example News" })).toBeNull(),
    );
    expect(within(streams).getByRole("link", { name: "Example Sports 1" })).toBeInTheDocument();
    // The list's own read: the attention section reads by status too, but not on a click.
    const sent = fake.requests
      .slice(beforeClick)
      .filter((r) => new URL(r.url).pathname === "/api/v1/status")
      .at(-1);
    expect(new URL(sent?.url ?? "").searchParams.get("status")).toBe("degraded");
    // The counts ignore the status filter, so they stay the filter's own buttons.
    expect(within(filter).getByRole("button", { name: "Up 1" })).toBeInTheDocument();
    expect(within(filter).getByRole("button", { name: "Degraded 1" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );

    await userEvent.click(within(filter).getByRole("button", { name: "Down 0" }));
    // Kept in the filter's own order, so one view has one address.
    await waitFor(() => expect(router.state.location.search).toEqual({ status: "down,degraded" }));
    await userEvent.click(within(filter).getByRole("button", { name: "All 2" }));
    await waitFor(() => expect(router.state.location.search).toEqual({}));
  });

  it("keeps an unknown status out of the address", async () => {
    const { fake } = seed();
    const { router } = render(fake, "/?status=down,sideways,up");
    await screen.findByRole("table", { name: "Streams" });
    expect(router.state.location.search).toEqual({ status: "down,up" });
  });

  it("follows status changes live: the rows, the counts, and one announcement for them", {
    timeout: 10_000,
  }, async () => {
    const { fake, primary, newsPrimary } = seed();
    const { events } = render(fake);
    await screen.findByRole("table", { name: "Streams" });
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    await waitFor(() => expect(screen.getByText("Live")).toBeInTheDocument());

    const change = fake.setStatus(primary.id, "down", "playlist_stalled: no new segment for 24 s");
    events.latest().emit(change.type, change.data, change.id);
    const news = fake.setStatus(
      newsPrimary.id,
      "down",
      "playlist_stalled: no new segment for 24 s",
    );
    events.latest().emit(news.type, news.data, news.id);

    const row = rowOf("Example Sports 1");
    await waitFor(() => expect(within(row).getAllByRole("cell")[0]).toHaveTextContent("Down"));
    expect(within(row).getAllByRole("cell")[2]).toHaveTextContent(
      "primary: playlist_stalled: no new segment for 24 s",
    );
    const filter = screen.getByRole("group", { name: "Filter by status" });
    expect(within(filter).getByRole("button", { name: "Down 2" })).toBeInTheDocument();
    expect(within(filter).getByRole("button", { name: "Degraded 0" })).toBeInTheDocument();
    await waitFor(() => expect(heard.length).toBeGreaterThan(0), { timeout: 3_000 });
    // The reads that follow (the attention section's, the stream's) find the same statuses:
    // nothing more is said.
    await new Promise((resolve) => setTimeout(resolve, ANNOUNCE_AFTER_MS + 2_500));
    expect(heard).toEqual(["Example Sports 1 is now down. Example News is now down."]);
  });

  it("announces a change that a read finds, such as one a resync's reload brings back", async () => {
    const { fake, newsPrimary } = seed();
    const { events } = render(fake);
    await screen.findByRole("table", { name: "Streams" });
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    await waitFor(() => expect(screen.getByText("Live")).toBeInTheDocument());

    // The change happened while the server's view had a gap: no event carries it.
    fake.setStatus(newsPrimary.id, "down", "playlist_stalled: no new segment for 24 s");
    events.latest().emit("resync", { reason: "server_gap" }, "r1");
    await waitFor(
      () => expect(within(rowOf("Example News")).getAllByRole("cell")[0]).toHaveTextContent("Down"),
      { timeout: 3_000 },
    );
    await waitFor(() => expect(heard).toEqual(["Example News is now down."]), { timeout: 3_000 });
  });

  it("announces a stream past the list's first page that comes to need attention", {
    timeout: 10_000,
  }, async () => {
    const fake = new FakeApi();
    fake.pageSize = 2;
    const up = (name: string) => {
      const [endpoint] = fake.addChannel(name, {}, [
        { name: "primary", url: `https://origin.example.com/${name}/master.m3u8` },
      ]).endpoints;
      if (endpoint === undefined) throw new Error();
      fake.setStatus(endpoint.id, "up", "all checks pass");
      return endpoint;
    };
    up("Example Alpha");
    up("Example Bravo");
    const charlie = up("Example Charlie");
    const echo = up("Example Echo");
    fake.setStatus(echo.id, "degraded", "segment_slow: 1.4x");
    const { events } = render(fake);
    await waitFor(() => expect(needingAttention()).toEqual(["Example Echo"]));
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");

    // No list holds Example Charlie: it shows up only as the attention section reads again.
    const down = fake.setStatus(charlie.id, "down", "playlist_stalled: 24 s");
    events.latest().emit(down.type, down.data, down.id);
    await waitFor(() => expect(needingAttention()).toEqual(["Example Charlie", "Example Echo"]), {
      timeout: 4_000,
    });
    await waitFor(() => expect(heard).toEqual(["Example Charlie is now down."]), {
      timeout: 3_000,
    });
  });

  /** `count` streams, each with one endpoint the fake judges `status`. */
  function streams(
    fake: FakeApi,
    count: number,
    status: Status,
    name: (i: number) => string | number = (i) => i,
  ) {
    return Array.from({ length: count }, (_, i) => {
      const label = `Example ${String(name(i)).padStart(3, "0")}`;
      const [endpoint] = fake.addChannel(label, {}, [
        { name: "primary", url: `https://origin.example.com/${i}/master.m3u8` },
      ]).endpoints;
      if (endpoint === undefined) throw new Error();
      fake.setStatus(endpoint.id, status, `${status} for the test`);
      return endpoint;
    });
  }

  it("says nothing of a long-down stream that comes into a full section as another leaves it", {
    timeout: 10_000,
  }, async () => {
    const fake = new FakeApi();
    // One more down stream than the section holds, all down before the page opens.
    const [recovers] = streams(fake, ATTENTION_CAP + 1, "down");
    if (recovers === undefined) throw new Error();
    fake.heartbeat();
    const { queryClient } = render(fake);
    await waitFor(() => expect(needingAttention()).toHaveLength(ATTENTION_CAP));
    const leftOut = `Example ${ATTENTION_CAP}`;
    expect(needingAttention()).not.toContain(leftOut);
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));

    // One recovers, and the next read has room for the stream the cap left out.
    fake.setStatus(recovers.id, "up", "all checks pass");
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    await waitFor(() => expect(needingAttention()).toContain(leftOut));
    await new Promise((resolve) => setTimeout(resolve, ANNOUNCE_AFTER_MS + 500));
    // The list's first page holds the one that recovered; the other has not moved.
    expect(heard).toEqual(["Example 000 is now up."]);
  });

  it("says a stream that goes down while unknown streams fill the section", {
    timeout: 10_000,
  }, async () => {
    const fake = new FakeApi();
    streams(fake, ATTENTION_CAP + 20, "unknown");
    // Past the list's first page, and up.
    const [outage] = streams(fake, 1, "up", () => "Outage");
    if (outage === undefined) throw new Error();
    fake.heartbeat();
    const { queryClient } = render(fake);
    await waitFor(() => expect(needingAttention()).toHaveLength(ATTENTION_CAP));
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));

    fake.setStatus(outage.id, "down", "manifest_unreachable: 404");
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    await waitFor(() => expect(needingAttention()[0]).toBe("Example Outage"));
    await waitFor(() => expect(heard).toEqual(["Example Outage is now down."]), {
      timeout: 3_000,
    });
  });

  it("says a stream that goes down into a status the cap cut short", {
    timeout: 10_000,
  }, async () => {
    const fake = new FakeApi();
    // Pages of two: the list's first page holds two streams that stay up.
    fake.pageSize = 2;
    streams(fake, 2, "up", (i) => `Up ${i}`);
    // Older than the down streams, so it comes into the section ahead of them.
    const [outage] = streams(fake, 1, "up", () => "Outage");
    if (outage === undefined) throw new Error();
    streams(fake, ATTENTION_CAP + 1, "down");
    fake.heartbeat();
    const { queryClient } = render(fake);
    await waitFor(() => expect(needingAttention()).toHaveLength(ATTENTION_CAP), {
      timeout: 4_000,
    });
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));

    fake.setStatus(outage.id, "down", "manifest_unreachable: 404");
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    await waitFor(() => expect(needingAttention()[0]).toBe("Example Outage"), {
      timeout: 4_000,
    });
    await waitFor(() => expect(heard).toEqual(["Example Outage is now down."]), {
      timeout: 3_000,
    });
  });

  it("keeps the live state in the sticky header, and dims what may be out of date", async () => {
    const { fake } = seed();
    // Holds the overview's reads, to see the page while a resync's reload is on its way.
    const answer = fetchHandler(fake);
    let held: Promise<void> | undefined;
    let release = () => {};
    const { events } = renderApp(async (request) => {
      if (held !== undefined && new URL(request.url).pathname === "/api/v1/status") await held;
      return answer(request);
    }, "/");
    await screen.findByRole("table", { name: "Streams" });
    const reads = () =>
      fake.requests.filter((r) => new URL(r.url).pathname === "/api/v1/status").length;
    const before = reads();
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    // The fresh stream's own reload lands first.
    await waitFor(() => expect(reads()).toBeGreaterThan(before));
    const header = appHeader();
    await waitFor(() => expect(within(header).getByText("Live")).toBeInTheDocument());
    expect(screen.getByRole("main")).not.toHaveTextContent(/\bLive\b/);
    expect(within(rowOf("Example Sports 1")).queryByText(/as of/)).not.toBeInTheDocument();

    held = new Promise((resolve) => {
      release = resolve;
    });
    events.latest().emit("resync", { reason: "server_gap" }, "r1");
    await waitFor(() => expect(within(header).getByText("Reloading")).toBeInTheDocument());
    const row = rowOf("Example Sports 1");
    // Labelled in words, not by colour or fading alone.
    expect(within(row).getAllByRole("cell")[0]).toHaveTextContent(/^Degradedas of \d/);
    expect(within(row).getByRole("img")).toHaveAccessibleName(/^As of \d.*: Last 60 minutes/);
    expect(within(row).getByText("Degraded").closest("[data-not-live]")).not.toBeNull();
    // Written once, by the badge: nothing is drawn over the strip's cells.
    expect(within(row).getAllByText(/as of \d/)).toHaveLength(1);
    expect(within(row).getAllByRole("cell")[3]).not.toHaveTextContent(/as of/);

    held = undefined;
    release();
    await waitFor(() => expect(within(header).getByText("Live")).toBeInTheDocument());
    expect(within(rowOf("Example Sports 1")).queryByText(/as of/)).not.toBeInTheDocument();
    expect(document.querySelector("[data-not-live]")).toBeNull();
  });

  it("shows no live state in the header of a page that does not follow it", async () => {
    const { fake } = seed();
    const { events } = render(fake);
    await screen.findByRole("table", { name: "Streams" });
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    await waitFor(() => expect(within(appHeader()).getByText("Live")).toBeInTheDocument());

    // The stream stays open a while for the next page, but Settings shows no status.
    await userEvent.click(
      within(screen.getByRole("navigation", { name: "Main" })).getByRole("link", {
        name: "Settings",
      }),
    );
    await screen.findByRole("heading", { name: "Settings", level: 1 });
    expect(events.latest().closed).toBe(false);
    expect(within(appHeader()).queryByText(/Live|Connecting/)).toBeNull();
  });

  it("pins every stream that needs attention above the list, worst first, past the list's first page", async () => {
    const fake = new FakeApi();
    // Pages of two: the list shows the first two streams, both up.
    fake.pageSize = 2;
    const up = (name: string) => {
      const [endpoint] = fake.addChannel(name, {}, [
        { name: "primary", url: `https://origin.example.com/${name}/master.m3u8` },
      ]).endpoints;
      if (endpoint === undefined) throw new Error();
      fake.setStatus(endpoint.id, "up", "all checks pass");
      return endpoint;
    };
    up("Example Alpha");
    up("Example Bravo");
    up("Example Charlie");
    // A stream with no endpoint is unknown: nothing watches it.
    fake.addChannel("Example Delta", {}, []);
    fake.setStatus(up("Example Echo").id, "degraded", "segment_slow: 1.4x");
    fake.setStatus(up("Example Foxtrot").id, "down", "playlist_stalled: 24 s");
    render(fake);

    await waitFor(() =>
      expect(needingAttention()).toEqual(["Example Foxtrot", "Example Echo", "Example Delta"]),
    );
    const streams = screen.getByRole("table", { name: "Streams" });
    expect(within(streams).queryByRole("link", { name: "Example Foxtrot" })).toBeNull();
    // Each status read on its own, worst first, and nothing that is up.
    const asked = fake.requests
      .filter((r) => new URL(r.url).pathname === "/api/v1/status")
      .map((r) => new URL(r.url).searchParams.get("status"))
      .filter((status) => status !== null);
    expect(asked).toEqual(["down", "degraded", "unknown"]);
    const section = screen.getByRole("region", { name: /Needs attention/ });
    expect(within(section).queryByText(/Showing/)).toBeNull();
  });

  it("follows the streams that need attention live", async () => {
    const { fake, cdnB, newsPrimary } = seed();
    const { events } = render(fake);
    await waitFor(() => expect(needingAttention()).toEqual(["Example Sports 1"]));
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");

    // Example News goes down: it was not in the section, so the section is read again.
    const down = fake.setStatus(newsPrimary.id, "down", "playlist_stalled: 24 s");
    events.latest().emit(down.type, down.data, down.id);
    await waitFor(() => expect(needingAttention()).toEqual(["Example News", "Example Sports 1"]), {
      timeout: 4_000,
    });

    // Example Sports 1 recovers: it leaves the section at once, before any read.
    const recovered = fake.setStatus(cdnB.id, "up", "all checks pass");
    events.latest().emit(recovered.type, recovered.data, recovered.id);
    await waitFor(() => expect(needingAttention()).toEqual(["Example News"]));
  });

  it("says so when every stream is up", async () => {
    const fake = new FakeApi();
    const [endpoint] = fake.addChannel("Example News", {}, [
      { name: "primary", url: "https://origin.example.com/news/master.m3u8" },
    ]).endpoints;
    if (endpoint === undefined) throw new Error();
    fake.setStatus(endpoint.id, "up", "all checks pass");
    render(fake);
    const section = await screen.findByRole("region", { name: /Needs attention/ });
    expect(await within(section).findByText("Every stream is up.")).toBeInTheDocument();
    // The down read counts none at the other statuses either: they are not read.
    const asked = fake.requests
      .filter((r) => new URL(r.url).pathname === "/api/v1/status")
      .map((r) => new URL(r.url).searchParams.get("status"))
      .filter((status) => status !== null);
    expect(asked).toEqual(["down"]);
  });

  it("never shows the all-clear as current while the page is not live", async () => {
    const fake = new FakeApi();
    const [endpoint] = fake.addChannel("Example News", {}, [
      { name: "primary", url: "https://origin.example.com/news/master.m3u8" },
    ]).endpoints;
    if (endpoint === undefined) throw new Error();
    fake.setStatus(endpoint.id, "up", "all checks pass");
    // Holds the overview's reads, to see the page while a resync's reload is on its way.
    const answer = fetchHandler(fake);
    let held: Promise<void> | undefined;
    let release = () => {};
    const { events } = renderApp(async (request) => {
      if (held !== undefined && new URL(request.url).pathname === "/api/v1/status") await held;
      return answer(request);
    }, "/");
    const section = await screen.findByRole("region", { name: /Needs attention/ });
    await within(section).findByText("Every stream is up.");
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    await waitFor(() => expect(within(appHeader()).getByText("Live")).toBeInTheDocument());
    expect(within(section).queryByText(/as of/)).toBeNull();
    expect(section.querySelector("[data-not-live]")).toBeNull();

    held = new Promise((resolve) => {
      release = resolve;
    });
    events.latest().emit("resync", { reason: "server_gap" }, "r1");
    await waitFor(() => expect(within(appHeader()).getByText("Reloading")).toBeInTheDocument());
    // Dimmed and labelled in words, as the table's rows would be: a wall scrolled past the
    // banner must not read an all-clear from before the stream stopped as current.
    expect(
      within(section).getByText("Every stream is up.").closest("[data-not-live]"),
    ).not.toBeNull();
    expect(within(section).getByText(/^as of \d/)).toBeInTheDocument();

    held = undefined;
    release();
    await waitFor(() => expect(within(appHeader()).getByText("Live")).toBeInTheDocument());
    expect(within(section).queryByText(/as of/)).toBeNull();
    expect(section.querySelector("[data-not-live]")).toBeNull();
  });

  it("says when more streams need attention than the section holds", async () => {
    const fake = new FakeApi();
    for (let i = 0; i <= ATTENTION_CAP; i += 1) {
      fake.addChannel(`Example ${String(i).padStart(3, "0")}`, {}, []);
    }
    render(fake);
    const section = await screen.findByRole("region", { name: /Needs attention/ });
    expect(
      await within(section).findByText(
        `Showing the first ${ATTENTION_CAP} of ${ATTENTION_CAP + 1} streams that need attention.`,
        { exact: false },
      ),
    ).toBeInTheDocument();
    expect(needingAttention()).toHaveLength(ATTENTION_CAP);
  });

  it("fills the section worst first: a stream that goes down is shown past more unknown ones than it holds", async () => {
    const fake = new FakeApi();
    // Every agent gone: more unknown streams than the section holds, all older than the outage.
    for (let i = 0; i < ATTENTION_CAP + 20; i += 1) {
      fake.addChannel(`Example ${String(i).padStart(3, "0")}`, {}, []);
    }
    const [endpoint] = fake.addChannel("Example Outage", {}, [
      { name: "primary", url: "https://origin.example.com/outage/master.m3u8" },
    ]).endpoints;
    if (endpoint === undefined) throw new Error();
    fake.setStatus(endpoint.id, "down", "manifest_unreachable: 404");
    render(fake);

    const section = await screen.findByRole("region", { name: /Needs attention/ });
    await waitFor(() => expect(needingAttention()[0]).toBe("Example Outage"));
    expect(needingAttention()).toHaveLength(ATTENTION_CAP);
    expect(
      within(section).getByText(
        `Showing the first ${ATTENTION_CAP} of ${ATTENTION_CAP + 21} streams that need attention.`,
        { exact: false },
      ),
    ).toBeInTheDocument();
  });

  it("says the section is full when the cap ends exactly where a status does", async () => {
    const fake = new FakeApi();
    for (let i = 0; i < ATTENTION_CAP; i += 1) {
      const [endpoint] = fake.addChannel(`Example ${String(i).padStart(3, "0")}`, {}, [
        { name: "primary", url: `https://origin.example.com/${i}/master.m3u8` },
      ]).endpoints;
      if (endpoint === undefined) throw new Error();
      fake.setStatus(endpoint.id, "down", "playlist_stalled: 24 s");
    }
    // Unknown, so after every down stream: the cap leaves it out without reading its status.
    fake.addChannel("Example Unwatched", {}, []);
    render(fake);

    const section = await screen.findByRole("region", { name: /Needs attention/ });
    expect(
      await within(section).findByText(
        `Showing the first ${ATTENTION_CAP} of ${ATTENTION_CAP + 1} streams that need attention.`,
        { exact: false },
      ),
    ).toBeInTheDocument();
    expect(needingAttention()).not.toContain("Example Unwatched");
  });

  it("shows a stream once when it moves between the reads of two statuses", async () => {
    const fake = new FakeApi();
    const [endpoint] = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/sports/master.m3u8" },
    ]).endpoints;
    if (endpoint === undefined) throw new Error();
    fake.setStatus(endpoint.id, "down", "playlist_stalled: 24 s");
    fake.addChannel("Example Unwatched", {}, []);
    const answer = fetchHandler(fake);
    let moved = false;
    renderApp(async (request) => {
      const response = await answer(request);
      const url = new URL(request.url);
      if (
        !moved &&
        url.pathname === "/api/v1/status" &&
        url.searchParams.get("status") === "down"
      ) {
        moved = true;
        // Its agent goes away after the down streams are read, before the unknown ones are.
        fake.setStatus(endpoint.id, "unknown", "no reports for 15 s");
      }
      return response;
    }, "/");

    await waitFor(() =>
      expect(needingAttention()).toEqual(["Example Sports 1", "Example Unwatched"]),
    );
    // The newer view of the two reads.
    const table = screen.getByRole("table", { name: "Streams that need attention" });
    const row = within(table).getByRole("link", { name: "Example Sports 1" }).closest("tr");
    expect(within(row as HTMLElement).getAllByRole("cell")[0]).toHaveTextContent("Unknown");
  });

  it("keeps showing the streams when reading them again fails, and says when they were read", async () => {
    const { fake } = seed();
    const answer = fetchHandler(fake);
    let failing = false;
    const { queryClient } = renderApp(async (request) => {
      if (failing && new URL(request.url).pathname === "/api/v1/status") {
        return new Response(
          JSON.stringify({
            type: "about:blank",
            title: "Unavailable",
            status: 503,
            code: "unavailable",
            detail: "the database is failing over",
          }),
          { status: 503, headers: { "content-type": "application/problem+json" } },
        );
      }
      return answer(request);
    }, "/");
    await screen.findByRole("table", { name: "Streams" });
    expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument();

    failing = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    const streams = screen.getByRole("region", { name: "Streams" });
    expect(
      await within(streams).findByText(
        /The streams could not be read again: the database is failing over\. The list, its strips, live-edge lag and speed are as read at \d/,
      ),
    ).toBeVisible();
    // Nothing is taken away: the rows stay, with their strips.
    expect(within(rowOf("Example Sports 1")).getByRole("img")).toBeInTheDocument();
    const attention = screen.getByRole("region", { name: /Needs attention/ });
    expect(
      within(attention).getByText(
        /The streams that need attention could not be read again: .* as read at \d/,
      ),
    ).toBeVisible();
    expect(within(attention).getByRole("table")).toBeInTheDocument();

    failing = false;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    await waitFor(() =>
      expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument(),
    );
  });

  it("notes a minute history far behind, and one not rolled up yet", async () => {
    const { fake } = seed();
    fake.rollupLagMs = 12 * 60_000;
    render(fake);
    expect(await screen.findByText(/The minute history is 12 min behind/)).toBeInTheDocument();
  });

  it("notes a minute history not rolled up yet", async () => {
    const { fake } = seed();
    fake.rollupLagMs = null;
    render(fake);
    expect(
      await screen.findByText(/The minute history has not been rolled up yet/),
    ).toBeInTheDocument();
  });

  it("says nothing of a rollup in its usual stride", async () => {
    const { fake } = seed();
    render(fake);
    await screen.findByRole("table", { name: "Streams" });
    expect(screen.queryByText(/minute history/)).not.toBeInTheDocument();
  });
});

describe("the overview's advisory marker", () => {
  it("counts a stream's advisories on its row and moves neither the order, the counts nor the section", async () => {
    const { fake, cdnB, newsPrimary } = seed();
    const advisory = (kind: string, summary: string) => ({
      kind,
      level: "warn" as const,
      severity: "advisory" as const,
      summary,
      rendition: null,
      since: "2027-01-15T07:40:00Z",
    });
    // News is up with two advisories; on Sports 1 one beside a check that degrades it, and a
    // warning judged degraded that is not an advisory.
    fake.setHealth(newsPrimary.id, {
      checks: [
        advisory("timestamps_ahead", "the newest segment ends 8.1 s ahead of the clock"),
        advisory("window_short", "the playlist lists 30 s, under 3 target durations (36 s)"),
      ],
    });
    fake.setHealth(cdnB.id, {
      checks: [
        { ...advisory("segment_slow", "downloads take 1.4x their duration"), severity: "down" },
        advisory("spec_breach", "EXT-X-VERSION appears twice"),
      ],
    });
    render(fake);

    await screen.findByRole("table", { name: "Streams" });
    const streamCell = (name: string) => within(rowOf(name)).getAllByRole("cell")[1];
    await waitFor(() => expect(streamCell("Example News")).toHaveTextContent("2 advisories"));
    expect(streamCell("Example Sports 1")).toHaveTextContent(/1 advisory$/);
    // A count only: the status, the order and the status counts are what they were.
    expect(within(rowOf("Example News")).getAllByRole("cell")[0]).toHaveTextContent(/^Up$/);
    const streams = screen.getByRole("table", { name: "Streams" });
    expect(
      within(streams)
        .getAllByRole("link")
        .map((link) => link.textContent),
    ).toEqual(["Example Sports 1", "Example News"]);
    const filter = screen.getByRole("group", { name: "Filter by status" });
    expect(within(filter).getByRole("button", { name: "Up 1" })).toBeInTheDocument();
    expect(within(filter).getByRole("button", { name: "Degraded 1" })).toBeInTheDocument();
    expect(filter).not.toHaveTextContent(/advisor/i);
    // Advisories never make a stream need attention.
    await screen.findByRole("table", { name: "Streams that need attention" });
    expect(needingAttention()).toEqual(["Example Sports 1"]);
  });
});
