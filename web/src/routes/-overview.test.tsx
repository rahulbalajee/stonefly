import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import type { Status } from "@/api/client";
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
  const link = screen.getByRole("link", { name });
  const row = link.closest("tr");
  if (row === null) throw new Error(`no row for ${name}`);
  return row;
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
      "cdn-b: segment_slow: downloads take 1.4x their duration",
      "",
      "12.4 s",
      "1.40x",
    ]);
    // The stream's strip is its worst endpoint in each minute; the newest minutes are open.
    const hour = within(row).getByRole("img");
    expect(hour).toHaveAccessibleName(
      "Last 60 minutes, oldest first: up for 56 min, degraded for 4 min. The last 5 min are still counting.",
    );
    expect(hour.querySelectorAll("[data-provisional]")).toHaveLength(5);
    expect(within(rowOf("Example News")).getAllByRole("cell")[4]).toHaveTextContent("None");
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
    await userEvent.click(within(filter).getByRole("button", { name: "Degraded 1" }));

    await waitFor(() => expect(router.state.location.search).toEqual({ status: "degraded" }));
    await waitFor(() => expect(screen.queryByRole("link", { name: "Example News" })).toBeNull());
    expect(screen.getByRole("link", { name: "Example Sports 1" })).toBeInTheDocument();
    const sent = fake.requests.filter((r) => new URL(r.url).pathname === "/api/v1/status").at(-1);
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

  it("follows a status change live: the row, the counts, and one announcement", async () => {
    const { fake, primary } = seed();
    const { events } = render(fake);
    await screen.findByRole("table", { name: "Streams" });
    events.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 0 }, "c0");
    await waitFor(() => expect(screen.getByText("Live")).toBeInTheDocument());

    const change = fake.setStatus(primary.id, "down", "playlist_stalled: no new segment for 24 s");
    events.latest().emit(change.type, change.data, change.id);

    const row = rowOf("Example Sports 1");
    await waitFor(() => expect(within(row).getAllByRole("cell")[0]).toHaveTextContent("Down"));
    expect(within(row).getAllByRole("cell")[2]).toHaveTextContent(
      "primary: playlist_stalled: no new segment for 24 s",
    );
    const filter = screen.getByRole("group", { name: "Filter by status" });
    expect(within(filter).getByRole("button", { name: "Down 1" })).toBeInTheDocument();
    expect(within(filter).getByRole("button", { name: "Degraded 0" })).toBeInTheDocument();
    await waitFor(
      () =>
        expect(screen.getByRole("status", { name: "Status changes" })).toHaveTextContent(
          "Example Sports 1 is now down.",
        ),
      { timeout: 3_000 },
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
