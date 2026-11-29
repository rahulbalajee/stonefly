import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { monitoringKeys } from "@/api/monitoring";
import { listen } from "@/test/announcements";
import { EXAMPLE_EDGE, examplePoll, exampleSample, FakeApi, fetchHandler } from "@/test/fake-api";
import { problem, renderApp } from "@/test/render";
import { pageHolds } from "@/test/secrets";

function render(fake: FakeApi, path: string) {
  return renderApp(fetchHandler(fake), path);
}

const STALLED = "playlist_stalled: no new segment for 24 s (4 s target duration)";

/** The sticky app header, the one around the main navigation. */
function appHeader(): HTMLElement {
  const header = screen.getByRole("navigation", { name: "Main" }).closest("header");
  if (header === null) throw new Error("no app header");
  return header;
}

function seed() {
  const fake = new FakeApi();
  const profile = fake.addAuthProfile("Example CDN token", ["*.example.net"], {
    kind: "static",
    headers: { "x-cdn-token": "synthetic-secret-value-1234" },
  });
  const { channel, endpoints } = fake.addChannel("Example Sports 1", {}, [
    { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
    {
      name: "cdn-b",
      url: "https://cdn.example.net/live/master.m3u8",
      auth_profile_id: profile.id,
    },
  ]);
  const [primary, cdnB] = endpoints;
  if (primary === undefined || cdnB === undefined) throw new Error();
  fake.setStatus(primary.id, "up", "all checks pass", { lagMs: 8_200, speedRatio: 0.31 });
  fake.setStatus(cdnB.id, "down", STALLED, {
    checks: [
      {
        kind: "playlist_stalled",
        level: "fail",
        severity: "down",
        rendition: "720p/index.m3u8",
        summary: "no new segment for 24 s (4 s target duration)",
        since: "2027-01-15T07:59:40Z",
      },
      {
        kind: "segment_slow",
        level: "ok",
        severity: "down",
        rendition: null,
        summary: "downloads take 0.31x their duration",
        since: "2027-01-15T07:40:00Z",
      },
    ],
  });
  return { fake, channel, primary, cdnB };
}

describe("a stream's page", () => {
  it("shows the stream's status, and each endpoint's checks with their evidence", async () => {
    const { fake, channel } = seed();
    render(fake, `/streams/${channel.id}`);

    const status = await screen.findByRole("region", { name: "Status" });
    expect(status).toHaveTextContent("Down");
    expect(status).toHaveTextContent(`cdn-b: ${STALLED}`);

    const cdnB = screen.getByRole("region", { name: "Endpoint cdn-b" });
    const checks = within(cdnB).getByRole("table", { name: "Checks of endpoint cdn-b" });
    const stalled = within(checks).getByRole("row", { name: /Playlist stalled/ });
    expect(stalled).toHaveTextContent("Failing");
    expect(stalled).toHaveTextContent("no new segment for 24 s (4 s target duration)");
    expect(stalled).toHaveTextContent("720p/index.m3u8");
    expect(within(cdnB).getByText(FakeApi.AGENT_ID)).toBeInTheDocument();
    const primary = screen.getByRole("region", { name: "Endpoint primary" });
    expect(within(primary).getByText("8.2 s")).toBeInTheDocument();
    // cdn-b has measured neither: said as the strip's legend says it, never "None".
    const fact = (term: string) => within(cdnB).getByText(term).nextElementSibling;
    expect(fact("Live-edge lag")).toHaveTextContent(/^No data$/);
    expect(fact("Speed")).toHaveTextContent(/^No data$/);
  });

  it("gives the endpoint table a status column", async () => {
    const { fake, channel } = seed();
    render(fake, `/streams/${channel.id}`);
    const table = await screen.findByRole("table", { name: "Endpoints" });
    await waitFor(() =>
      expect(within(table).getByRole("row", { name: /cdn-b/ })).toHaveTextContent("Down"),
    );
    expect(within(table).getByRole("row", { name: /primary/ })).toHaveTextContent("Up");
  });

  it("shows an endpoint's timeline at each resolution, with the reason of each run", async () => {
    const { fake, channel, cdnB } = seed();
    fake.timelines.set(cdnB.id, {
      poll: [
        {
          start: "2027-01-15T07:59:20Z",
          status: "up",
          reason: "all checks pass",
          polls_up: 1,
          polls_degraded: 0,
          polls_down: 0,
          polls_unknown: 0,
          failed_reads: 0,
          samples: 1,
          failed_samples: 0,
          bytes: 4_620,
          provisional: false,
        },
        {
          start: "2027-01-15T07:59:40Z",
          status: "down",
          reason: STALLED,
          polls_up: 0,
          polls_degraded: 0,
          polls_down: 1,
          polls_unknown: 0,
          failed_reads: 0,
          samples: 0,
          failed_samples: 0,
          bytes: 2_310,
          provisional: false,
        },
      ],
    });
    const { router } = render(fake, `/streams/${channel.id}?endpoint=${cdnB.id}`);

    const history = await screen.findByRole("region", { name: "History" });
    const timeline = await within(history).findByRole("img");
    expect(timeline).toHaveAccessibleName(
      `2 rounds with reads, oldest first: up for 1 round, down for 1 round (${STALLED}).`,
    );
    expect(timeline.querySelector('[data-status="down"]')).toHaveAttribute(
      "title",
      expect.stringContaining(STALLED),
    );
    // As on the overview's strips, the worse the taller: never colour alone.
    const height = (status: string) =>
      Number.parseFloat(
        (timeline.querySelector(`[data-status="${status}"]`) as HTMLElement).style.height,
      );
    expect(height("down")).toBeGreaterThan(height("up"));

    await userEvent.click(within(history).getByRole("button", { name: "Hours" }));
    await waitFor(() =>
      expect(router.state.location.search).toEqual({ endpoint: cdnB.id, resolution: "hour" }),
    );
    const sent = fake.requests.filter((r) => r.url.includes("/timeline")).at(-1);
    expect(new URL(sent?.url ?? "").searchParams.get("resolution")).toBe("hour");
    expect(await within(history).findByRole("img")).toHaveAccessibleName("No reads in this range.");
    // Said in words on screen too, not only to screen readers: an empty bar alone explains nothing.
    expect(within(history).getByText("No reads in this range.")).toBeVisible();
  });

  it("lists status changes and pages the request log, which shows the edge and never a secret", async () => {
    const { fake, channel, cdnB } = seed();
    fake.pageSize = 2;
    fake.polls.set(cdnB.id, [
      examplePoll("2027-01-15T07:59:00Z", "up"),
      examplePoll("2027-01-15T07:59:20Z", "up"),
      examplePoll("2027-01-15T07:59:40Z", "down", true),
    ]);
    fake.samples.set(cdnB.id, [exampleSample("2027-01-15T07:59:30Z", 18_451)]);
    render(fake, `/streams/${channel.id}?endpoint=${cdnB.id}`);

    const changes = await screen.findByRole("list", { name: /Status changes of cdn-b/ });
    expect(within(changes).getAllByRole("listitem")[0]).toHaveTextContent(STALLED);

    const rounds = await screen.findByRole("table", { name: "Reload rounds, newest first" });
    expect(within(rounds).getAllByRole("row")).toHaveLength(3);
    // The log is read on a beat, and says when: "the last hour" of when it was read.
    expect(
      screen.getByText(/^The last hour, as read at \d{1,2}:\d{2}:\d{2}/, { exact: false }),
    ).toBeVisible();
    expect(within(rounds).getAllByRole("row")[1]).toHaveTextContent("2 read, 1 failed");
    await userEvent.click(screen.getByRole("button", { name: "Show older rounds" }));
    await waitFor(() => expect(within(rounds).getAllByRole("row")).toHaveLength(4));
    expect(screen.queryByRole("button", { name: "Show older rounds" })).not.toBeInTheDocument();

    const first = within(rounds).getAllByRole("row")[1] as HTMLElement;
    await userEvent.click(within(first).getByText("2 requests"));
    expect(within(first).getAllByText(EXAMPLE_EDGE).length).toBeGreaterThan(0);
    expect(
      within(first).getByText("the origin answered 404 Not Found", { exact: false }),
    ).toBeVisible();
    expect(within(first).getAllByText("Hit from cloudfront").length).toBeGreaterThan(0);
    // Each request as the server stored it, its secret redacted; and nothing of the profile's.
    expect(within(first).getAllByText(/token=REDACTED/).length).toBeGreaterThan(0);
    expect(pageHolds("synthetic-secret-value-1234")).toBe(false);

    await userEvent.click(screen.getByRole("button", { name: "Segment downloads" }));
    const downloads = await screen.findByRole("table", { name: "Segment downloads, newest first" });
    expect(within(downloads).getAllByRole("row")[1]).toHaveTextContent("18451");
    expect(within(downloads).getAllByRole("row")[1]).toHaveTextContent("0.31x");

    // The auth profile's secret is never part of what the page shows, in text or in markup.
    expect(pageHolds("synthetic-secret-value-1234")).toBe(false);
  });

  it("follows a status change live and reads the checks behind it again", async () => {
    const { fake, channel, primary } = seed();
    const { events } = render(fake, `/streams/${channel.id}`);
    const primaryRegion = await screen.findByRole("region", { name: "Endpoint primary" });
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");

    const reads = () =>
      fake.requests.filter((r) => r.url.endsWith(`/channels/${channel.id}/status`)).length;
    await waitFor(() => expect(reads()).toBeGreaterThanOrEqual(2));
    const before = reads();
    const change = fake.setStatus(primary.id, "degraded", "segment_slow: downloads take 1.3x", {
      checks: [
        {
          kind: "segment_slow",
          level: "warn",
          severity: "down",
          rendition: null,
          summary: "downloads take 1.3x their duration",
          since: "2027-01-15T08:00:20Z",
        },
      ],
    });
    events.latest().emit(change.type, change.data, change.id);

    await waitFor(() => expect(within(primaryRegion).getByText("Degraded")).toBeInTheDocument());
    await waitFor(() => expect(reads()).toBeGreaterThan(before));
    expect(
      await within(primaryRegion).findByText("downloads take 1.3x their duration"),
    ).toBeInTheDocument();
  });

  it("announces the stream's own status changes, once", { timeout: 10_000 }, async () => {
    const { fake, channel, cdnB } = seed();
    const { events } = render(fake, `/streams/${channel.id}`);
    const status = await screen.findByRole("region", { name: "Status" });
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    const recovered = fake.setStatus(cdnB.id, "up", "all checks pass");
    events.latest().emit(recovered.type, recovered.data, recovered.id);
    await waitFor(() => expect(status).toHaveTextContent("Up"));
    await waitFor(() => expect(heard).toEqual(["Example Sports 1 is now up."]), {
      timeout: 3_000,
    });
  });

  it("dims the stream's status while a resync reloads it, and labels it in words", async () => {
    const { fake, channel } = seed();
    const answer = fetchHandler(fake);
    const statusPath = `/api/v1/channels/${channel.id}/status`;
    let held: Promise<void> | undefined;
    let release = () => {};
    const { events } = renderApp(async (request) => {
      if (held !== undefined && new URL(request.url).pathname === statusPath) await held;
      return answer(request);
    }, `/streams/${channel.id}`);
    const status = await screen.findByRole("region", { name: "Status" });
    const reads = () => fake.requests.filter((r) => new URL(r.url).pathname === statusPath).length;
    const before = reads();
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    await waitFor(() => expect(reads()).toBeGreaterThan(before));
    const header = appHeader();
    await waitFor(() => expect(within(header).getByText("Live")).toBeInTheDocument());
    expect(status).not.toHaveTextContent(/as of/);

    held = new Promise((resolve) => {
      release = resolve;
    });
    events.latest().emit("resync", { reason: "server_gap" }, "r1");
    await waitFor(() => expect(within(header).getByText("Reloading")).toBeInTheDocument());
    expect(status).toHaveTextContent(/Downas of \d/);
    const cdnB = screen.getByRole("region", { name: "Endpoint cdn-b" });
    expect(cdnB).toHaveTextContent(/Downas of \d/);
    const table = screen.getByRole("table", { name: "Endpoints" });
    expect(within(table).getByRole("row", { name: /cdn-b/ })).toHaveTextContent(/as of \d/);
    // History is what happened, not a status that may have moved since: never dimmed.
    expect(screen.getByRole("region", { name: "History" })).not.toHaveTextContent(/as of \d/);

    held = undefined;
    release();
    await waitFor(() => expect(within(header).getByText("Live")).toBeInTheDocument());
    expect(status).not.toHaveTextContent(/as of/);
  });

  it("keeps showing the stream's status when reading it again fails, and says when it was read", async () => {
    const { fake, channel } = seed();
    const answer = fetchHandler(fake);
    const statusPath = `/api/v1/channels/${channel.id}/status`;
    let failing = false;
    const { queryClient } = renderApp(async (request) => {
      if (failing && new URL(request.url).pathname === statusPath) {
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
    }, `/streams/${channel.id}`);
    const status = await screen.findByRole("region", { name: "Status" });

    failing = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.channelStatus(channel.id) });
    expect(
      await screen.findByText(
        /This stream's status could not be read again: the database is failing over\. The checks below are as read at \d/,
      ),
    ).toBeVisible();
    // Not replaced by an error panel: the status and every endpoint's checks stay.
    expect(screen.queryByText("Could not load this stream's status")).not.toBeInTheDocument();
    expect(status).toHaveTextContent("Down");
    expect(screen.getByRole("region", { name: "Endpoint cdn-b" })).toBeInTheDocument();

    failing = false;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.channelStatus(channel.id) });
    await waitFor(() =>
      expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument(),
    );
  });

  it("keeps showing the request log when reading it again fails, and says when it was read", async () => {
    const { fake, channel, cdnB } = seed();
    fake.polls.set(cdnB.id, [examplePoll("2027-01-15T07:59:40Z", "down", true)]);
    fake.samples.set(cdnB.id, [exampleSample("2027-01-15T07:59:30Z", 18_451)]);
    const answer = fetchHandler(fake);
    let failing = false;
    const { queryClient } = renderApp(async (request) => {
      // The log has no events: its read on the beat is all that brings a newer hour.
      if (failing && /\/endpoints\/[^/]+\/(polls|samples)$/.test(new URL(request.url).pathname)) {
        return problem(503, "unavailable", "the database is failing over");
      }
      return answer(request);
    }, `/streams/${channel.id}?endpoint=${cdnB.id}`);
    const rounds = await screen.findByRole("table", { name: "Reload rounds, newest first" });
    expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument();

    failing = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.polls(cdnB.id) });
    expect(
      await screen.findByText(
        /^The reload rounds could not be read again: the database is failing over\. The rounds below are as read at \d/,
      ),
    ).toBeVisible();
    // Nothing is taken away: the rounds stay.
    expect(within(rounds).getAllByRole("row")).toHaveLength(2);

    failing = false;
    await userEvent.click(screen.getByRole("button", { name: "Segment downloads" }));
    const downloads = await screen.findByRole("table", { name: "Segment downloads, newest first" });
    failing = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.samples(cdnB.id) });
    expect(
      await screen.findByText(
        /^The segment downloads could not be read again: the database is failing over\. The downloads below are as read at \d/,
      ),
    ).toBeVisible();
    expect(within(downloads).getAllByRole("row")).toHaveLength(2);

    failing = false;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.samples(cdnB.id) });
    await waitFor(() =>
      expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument(),
    );
  });

  it("pauses an endpoint through its enabled flag, with the version it read", async () => {
    const { fake, channel, primary } = seed();
    render(fake, `/streams/${channel.id}`);
    const table = await screen.findByRole("table", { name: "Endpoints" });
    await userEvent.click(within(table).getByRole("button", { name: "Pause primary" }));

    await waitFor(() => expect(fake.endpoints.get(primary.id)?.enabled).toBe(false));
    const patch = fake.requests.find((r) => r.method === "PATCH");
    expect(patch?.body).toEqual({ enabled: false, version: 1 });
    expect(await within(table).findByRole("button", { name: "Resume primary" })).toBeEnabled();
  });

  it("after a version conflict, waits for the latest version before pausing again", async () => {
    const { fake, channel, primary } = seed();
    // Holds the read of the endpoints, to see what the page offers while it is on its way.
    const answer = fetchHandler(fake);
    let held: Promise<void> | undefined;
    let release = () => {};
    const { requests } = renderApp(async (request) => {
      if (held !== undefined && new URL(request.url).pathname === "/api/v1/endpoints") await held;
      return answer(request);
    }, `/streams/${channel.id}`);
    const table = await screen.findByRole("table", { name: "Endpoints" });
    // Another operator renames the endpoint after the page read it.
    fake.editEndpoint(primary.id, { name: "origin" });
    held = new Promise((resolve) => {
      release = resolve;
    });
    await userEvent.click(within(table).getByRole("button", { name: "Pause primary" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Someone changed this endpoint. Loading the latest version.",
    );
    // No second try with the version that just failed.
    expect(within(table).getByRole("button", { name: "Pause primary" })).toBeDisabled();
    held = undefined;
    release();
    const retry = await within(table).findByRole("button", { name: "Pause origin" });
    await waitFor(() => expect(retry).toBeEnabled());
    await userEvent.click(retry);
    await waitFor(() => expect(fake.endpoints.get(primary.id)?.enabled).toBe(false));
    const patches = requests.filter((r) => r.method === "PATCH");
    expect(patches).toHaveLength(2);
    expect(fake.requests.filter((r) => r.method === "PATCH").map((r) => r.body)).toEqual([
      { enabled: false, version: 1 },
      { enabled: false, version: 2 },
    ]);
  });
});
