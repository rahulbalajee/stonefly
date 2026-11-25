import {
  type InfiniteData,
  onlineManager,
  QueryClient,
  QueryObserver,
} from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fakeSources } from "@/test/fake-event-source";
import {
  ApiError,
  type ChannelOverview,
  type StatusChange,
  type StatusChangePage,
  type StatusOverview,
} from "./client";
import {
  LiveEvents,
  RESYNC_OVERDUE_MS,
  SILENT_RECONNECT_MS,
  STABLE_OPEN_MS,
  STALE_AFTER_MS,
} from "./events";
import { monitoringKeys } from "./monitoring";
import { HISTORY_PAGE_SIZE } from "./status";

const CHANNEL = "0000000c-0000-4000-8000-000000000001";
const ENDPOINT = "0000000e-0000-4000-8000-000000000002";
const OVERVIEW_KEY = monitoringKeys.statusOverview("", "");

function row(status: ChannelOverview["status"], version: number, endpointVersion: number) {
  return {
    id: CHANNEL,
    name: "Example Sports 1",
    labels: {},
    status,
    since: null,
    version,
    reason: `primary: ${status}`,
    endpoints: [
      {
        id: ENDPOINT,
        name: "primary",
        enabled: true,
        status,
        reason: status,
        since: null,
        version: endpointVersion,
        strip: [],
      },
    ],
  } satisfies ChannelOverview;
}

function overview(items: ChannelOverview[]): InfiniteData<StatusOverview, string | undefined> {
  return {
    pages: [
      {
        as_of: "2027-01-15T08:00:00Z",
        counts: { up: 1, degraded: 0, down: 0, unknown: 0 },
        strip_start: "2027-01-15T07:01:00Z",
        strip_provisional_from: "2027-01-15T07:56:00Z",
        items,
        next_cursor: null,
      },
    ],
    pageParams: [undefined],
  };
}

function change(
  id: string,
  to: ChannelOverview["status"],
  endpointVersion: number,
  channelVersion: number,
) {
  return {
    id,
    endpoint_id: ENDPOINT,
    channel_id: CHANNEL,
    from: "up",
    to,
    at: "2027-01-15T08:00:05Z",
    reason: `${to} now`,
    source: "ingest",
    recorded_at: "2027-01-15T08:00:05Z",
    endpoint: { status: to, reason: `${to} now`, since: null, version: endpointVersion },
    channel: { status: to, since: null, version: channelVersion },
  };
}

function shownRow(client: QueryClient) {
  return client.getQueryData<InfiniteData<StatusOverview>>(OVERVIEW_KEY)?.pages[0]?.items[0];
}

describe("the live event stream", () => {
  let client: QueryClient;
  let fake: ReturnType<typeof fakeSources>;
  let live: LiveEvents;

  beforeEach(() => {
    vi.useFakeTimers({ now: Date.parse("2027-01-15T08:00:00Z") });
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    fake = fakeSources();
    // A fixed draw makes every backoff the upper end of its range.
    live = new LiveEvents({ queryClient: client, createSource: fake.create, random: () => 1 });
  });

  afterEach(() => {
    live.stop();
    client.clear();
    vi.useRealTimers();
  });

  /** The server's heartbeat every 15 s for `ms`, each a view newer than the last. */
  function heartbeatsFor(ms: number) {
    for (let elapsed = 15_000; elapsed <= ms; elapsed += 15_000) {
      vi.advanceTimersByTime(15_000);
      fake.latest().emit("heartbeat", { live_as_of: new Date(Date.now()).toISOString() });
    }
  }

  it("opens one stream for every page that follows it, and closes it once none has for a while", () => {
    const releaseOverview = live.acquire();
    const releaseBanner = live.acquire();
    expect(fake.sources).toHaveLength(1);
    expect(fake.latest().url).toBe("/api/v1/events");
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");

    releaseOverview();
    releaseBanner();
    // Moving between pages releases and acquires again at once: keep the stream.
    const releaseDetail = live.acquire();
    heartbeatsFor(120_000);
    expect(fake.latest().closed).toBe(false);
    expect(fake.sources).toHaveLength(1);

    releaseDetail();
    heartbeatsFor(45_000);
    vi.advanceTimersByTime(14_999);
    expect(fake.latest().closed).toBe(false);
    vi.advanceTimersByTime(1);
    expect(fake.latest().closed).toBe(true);
    expect(live.getSnapshot().connection).toBe("idle");
  });

  it("applies a status event's views only when they are newer than the ones shown", () => {
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    live.acquire();
    const source = fake.latest();
    source.emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");

    source.emit("status", change("c2", "down", 9, 6), "c2");
    expect(shownRow(client)).toMatchObject({ status: "down", version: 6 });

    // An event read earlier arrives later: its views are older and change nothing.
    source.emit("status", change("c1", "degraded", 8, 5), "c1");
    expect(shownRow(client)).toMatchObject({ status: "down", version: 6 });
    expect(shownRow(client)?.endpoints[0]).toMatchObject({ status: "down", version: 9 });
  });

  it("records every change in the history, an older one included", () => {
    const historyKey = monitoringKeys.statusChanges(ENDPOINT);
    client.setQueryData<InfiniteData<StatusChangePage, string | undefined>>(historyKey, {
      pages: [{ items: [], next_cursor: null }],
      pageParams: [undefined],
    });
    live.acquire();
    const source = fake.latest();
    source.emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    source.emit("status", change("c2", "down", 9, 6), "c2");
    source.emit("status", change("c1", "degraded", 8, 5), "c1");
    const history = client.getQueryData<InfiniteData<StatusChangePage>>(historyKey);
    expect(history?.pages[0]?.items.map((c) => c.id).sort()).toEqual(["c1", "c2"]);
  });

  it("keeps the history's first page to a page's size however many changes arrive", () => {
    const historyKey = monitoringKeys.statusChanges(ENDPOINT);
    const at = (minute: number) => new Date(Date.parse("2027-01-15T07:00:00Z") + minute * 60_000);
    const older: StatusChange[] = Array.from({ length: HISTORY_PAGE_SIZE }, (_, i) => {
      const when = at(HISTORY_PAGE_SIZE - i).toISOString();
      return {
        id: `old-${i}`,
        endpoint_id: ENDPOINT,
        channel_id: CHANNEL,
        from: "up",
        to: "down",
        at: when,
        reason: "r",
        source: "ingest",
        recorded_at: when,
      };
    });
    client.setQueryData<InfiniteData<StatusChangePage, string | undefined>>(historyKey, {
      pages: [{ items: older, next_cursor: "more" }],
      pageParams: [undefined],
    });
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    // A flapping endpoint on a wall left open for days.
    for (let i = 0; i < 50; i += 1) {
      fake.latest().emit("status", change(`new-${i}`, "down", 10 + i, 10 + i), `new-${i}`);
    }
    const items = client.getQueryData<InfiniteData<StatusChangePage>>(historyKey)?.pages[0]?.items;
    expect(items).toHaveLength(HISTORY_PAGE_SIZE);
    expect(items?.[0]?.id).toMatch(/^new-/);
  });

  it("reads an overview again soon when an event names an endpoint its row does not hold", async () => {
    // Read before the endpoint was added: the row holds another endpoint only.
    const before = row("up", 5, 7);
    const read = overview([
      { ...before, endpoints: before.endpoints.map((e) => ({ ...e, id: "other" })) },
    ]);
    const queryFn = vi.fn(async () => read);
    const observer = new QueryObserver(client, { queryKey: OVERVIEW_KEY, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    queryFn.mockClear();
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    await vi.advanceTimersByTimeAsync(2_000);
    expect(queryFn).toHaveBeenCalledTimes(1);
    unsubscribe();
  });

  it("reads a stream's page again when an event names an endpoint it does not show", async () => {
    const key = monitoringKeys.channelStatus(CHANNEL);
    const queryFn = vi.fn(async () => ({
      id: CHANNEL,
      name: "Example Sports 1",
      labels: {},
      status: "up",
      since: null,
      version: 6,
      reason: "other: up",
      endpoints: [],
    }));
    const observer = new QueryObserver(client, { queryKey: key, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    queryFn.mockClear();
    // The channel's view is not newer, so nothing shown moves: only the endpoint is missing.
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    await vi.advanceTimersByTimeAsync(10);
    expect(queryFn).toHaveBeenCalledTimes(1);
    unsubscribe();
  });

  it("reads an overview filtered by status again soon when a row moves out of the filter", async () => {
    const key = monitoringKeys.statusOverview("", "down");
    const queryFn = vi.fn(async () => overview([row("down", 6, 9)]));
    const observer = new QueryObserver(client, { queryKey: key, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    queryFn.mockClear();
    fake.latest().emit("status", change("c3", "up", 10, 7), "c3");
    await vi.advanceTimersByTimeAsync(1_999);
    expect(queryFn).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(queryFn).toHaveBeenCalledTimes(1);
    unsubscribe();
  });

  it("costs no read when an unfiltered overview holds the row that moves", async () => {
    const queryFn = vi.fn(async () => overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, { queryKey: OVERVIEW_KEY, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    queryFn.mockClear();
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    await vi.advanceTimersByTimeAsync(5_000);
    expect(shownRow(client)?.status).toBe("down");
    expect(queryFn).not.toHaveBeenCalled();
    unsubscribe();
  });

  it.each([
    ["status", "that is not JSON", "{not json"],
    // Schema drift: a change whose views are missing or of another shape.
    [
      "status",
      "without its endpoint's view",
      JSON.stringify({ ...change("c5", "down", 9, 6), endpoint: undefined }),
    ],
    [
      "status",
      "whose channel view has no version",
      JSON.stringify({ ...change("c5", "down", 9, 6), channel: { status: "down" } }),
    ],
    [
      "status",
      "naming a status the console does not know",
      JSON.stringify({ ...change("c5", "down", 9, 6), to: "sideways" }),
    ],
    [
      "status",
      "whose endpoint view names a status the console does not know",
      JSON.stringify({
        ...change("c5", "down", 9, 6),
        endpoint: { status: "sideways", reason: "r", since: null, version: 9 },
      }),
    ],
    ["channel", "that is not an object", "[]"],
    ["channel", "without the channel's view", JSON.stringify({ id: "c5", channel_id: CHANNEL })],
  ])("reloads what is shown on a %s event %s", async (type, _what, text) => {
    const queryFn = vi.fn(async () => overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, { queryKey: OVERVIEW_KEY, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    queryFn.mockClear();
    const proven = live.getSnapshot().lastLiveAt;
    vi.advanceTimersByTime(5_000);

    // Its id moved the cursor past it, so a resume would not bring it back: only a reload can.
    fake.latest().emitRaw(type, text, "c5");
    expect(live.getSnapshot().resyncPending).toBe(true);
    // A change nobody could read proves nothing about the server's view.
    expect(live.getSnapshot().lastLiveAt).toBe(proven);
    await vi.advanceTimersByTimeAsync(10);
    expect(queryFn).toHaveBeenCalledTimes(1);
    expect(live.getSnapshot().resyncPending).toBe(false);
    unsubscribe();
  });

  it("reloads what is shown when an event cannot be applied to what the cache holds", async () => {
    const queryFn = vi.fn(async () => overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, { queryKey: OVERVIEW_KEY, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    // An entry under the overview keys in a shape the event cannot be applied to.
    client.setQueryData(monitoringKeys.statusOverview("tier=x", ""), { broken: true });
    fake.latest().emit("status", change("c5", "down", 9, 6), "c5");
    expect(live.getSnapshot().resyncPending).toBe(true);
    unsubscribe();
  });

  it("tells listeners when a shown stream's status moves", () => {
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const moves: unknown[] = [];
    live.onChannelMove((move) => moves.push(move));
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    expect(moves).toEqual([
      { channelId: CHANNEL, name: "Example Sports 1", from: "up", to: "down" },
    ]);
  });

  it("resumes from the last event id after a drop, backing off longer each failed try", () => {
    live.acquire();
    const first = fake.latest();
    expect(first.resumedFrom).toBeNull();
    first.emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    first.emit("status", change("c1", "down", 8, 6), "c1");
    first.fail();
    expect(first.closed).toBe(true);
    expect(live.getSnapshot().connection).toBe("reconnecting");

    // The first retry waits up to a second.
    vi.advanceTimersByTime(999);
    expect(fake.sources).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(2);
    expect(fake.latest().resumedFrom).toBe("c1");

    // Refused (429 or 503 end an EventSource at once): wait twice as long.
    fake.latest().fail();
    vi.advanceTimersByTime(1_999);
    expect(fake.sources).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(3);

    // A resumed stream's ready has no id: the cursor stays where it was.
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:10Z", replayed: 1 });
    expect(live.getSnapshot().connection).toBe("open");
    fake.latest().fail();
    // A stream that opened and dropped at once does not reset the backoff: four seconds now.
    vi.advanceTimersByTime(3_999);
    expect(fake.sources).toHaveLength(3);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(4);
    expect(fake.latest().resumedFrom).toBe("c1");
  });

  it("resets the backoff once a stream has stayed open a while", () => {
    live.acquire();
    fake.latest().fail();
    vi.advanceTimersByTime(1_000);
    fake.latest().fail();
    vi.advanceTimersByTime(2_000);
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:03Z", replayed: 0 }, "c0");
    vi.advanceTimersByTime(STABLE_OPEN_MS - 1);
    fake.latest().fail();
    // Not yet stable: the backoff goes on growing, to four seconds.
    vi.advanceTimersByTime(3_999);
    expect(fake.sources).toHaveLength(3);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(4);

    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:30Z", replayed: 0 });
    heartbeatsFor(STABLE_OPEN_MS);
    fake.latest().fail();
    vi.advanceTimersByTime(999);
    expect(fake.sources).toHaveLength(4);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(5);

    // Refused from then on (503), with no stream opening: the old stream's time counts no more.
    fake.latest().fail();
    vi.advanceTimersByTime(1_999);
    expect(fake.sources).toHaveLength(5);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(6);
  });

  it("backs off from a server that opens the stream and ends it at once, up to the cap", () => {
    live.acquire();
    const waits: number[] = [];
    for (let attempt = 0; attempt < 7; attempt += 1) {
      // Every stream says ready, then is closed (a slow consumer after a large replay).
      fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 2_000 });
      fake.latest().emit("closed", { reason: "slow_consumer" });
      const before = fake.sources.length;
      let waited = 0;
      while (fake.sources.length === before) {
        vi.advanceTimersByTime(1_000);
        waited += 1_000;
      }
      waits.push(waited);
    }
    expect(waits).toEqual([1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000]);
  });

  it("caps the backoff and spreads reconnects over its range", () => {
    const random = vi.fn(() => 0);
    live.stop();
    live = new LiveEvents({ queryClient: client, createSource: fake.create, random });
    live.acquire();
    for (let attempt = 0; attempt < 8; attempt += 1) {
      fake.latest().fail();
      vi.runOnlyPendingTimers();
    }
    const before = fake.sources.length;
    fake.latest().fail();
    // At the lowest draw the wait is half the cap.
    vi.advanceTimersByTime(14_999);
    expect(fake.sources).toHaveLength(before);
    vi.advanceTimersByTime(1);
    expect(fake.sources).toHaveLength(before + 1);
  });

  it("reconnects from the cursor when the server ends the stream", () => {
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    fake.latest().emit("heartbeat", { live_as_of: "2027-01-15T08:00:15Z" }, "h1");
    fake.latest().emit("closed", { reason: "shutting_down" });
    expect(fake.latest().closed).toBe(true);
    expect(live.getSnapshot().lastClosedReason).toBe("shutting_down");
    vi.advanceTimersByTime(1_000);
    expect(fake.latest().resumedFrom).toBe("h1");
  });

  it("reloads what is shown on a fresh stream, not on a resumed one", async () => {
    // The page's first read is still on its way when the stream opens: it may predate it.
    const queryFn = vi
      .fn<() => Promise<InfiniteData<StatusOverview>>>()
      .mockImplementationOnce(() => new Promise(() => {}))
      .mockImplementation(async () => overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, { queryKey: OVERVIEW_KEY, queryFn });
    const unsubscribe = observer.subscribe(() => {});
    expect(queryFn).toHaveBeenCalledTimes(1);

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.waitFor(() => expect(queryFn).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(observer.getCurrentResult().isSuccess).toBe(true));

    fake.latest().fail();
    vi.advanceTimersByTime(1_000);
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:01Z", replayed: 0 });
    await vi.advanceTimersByTimeAsync(100);
    expect(queryFn).toHaveBeenCalledTimes(2);
    unsubscribe();
  });

  it("keeps a resync pending until a reload succeeds, whatever ids follow", async () => {
    let failing = true;
    const queryFn = vi.fn(async () => {
      if (failing) throw new Error("unavailable");
      return overview([row("up", 5, 7)]);
    });
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});

    live.acquire();
    const source = fake.latest();
    source.emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    const callsAfterReady = queryFn.mock.calls.length;
    source.emit("resync", { reason: "too_old" }, "r1");
    expect(live.getSnapshot().resyncPending).toBe(true);
    await vi.advanceTimersByTimeAsync(10);
    expect(queryFn.mock.calls.length).toBe(callsAfterReady + 1);
    expect(live.getSnapshot().resyncPending).toBe(true);

    // A later event id is no sign the reload happened.
    source.emit("heartbeat", { live_as_of: "2027-01-15T08:00:20Z" }, "h2");
    expect(live.getSnapshot().resyncPending).toBe(true);

    // The failed reload is tried again after a backoff, and this time it lands.
    failing = false;
    await vi.advanceTimersByTimeAsync(1_000);
    expect(queryFn.mock.calls.length).toBe(callsAfterReady + 2);
    expect(live.getSnapshot().resyncPending).toBe(false);
    unsubscribe();
  });

  it("reloads again after a reconnect when the stream dropped before the reload landed", async () => {
    let release: (() => void) | undefined;
    const queryFn = vi.fn(
      () =>
        new Promise<InfiniteData<StatusOverview>>((resolve) => {
          release = () => resolve(overview([row("up", 5, 7)]));
        }),
    );
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    release?.();
    await vi.advanceTimersByTimeAsync(10);
    fake.latest().emit("resync", { reason: "server_gap" }, "r1");
    await vi.advanceTimersByTimeAsync(10);
    const calls = queryFn.mock.calls.length;
    fake.latest().fail();
    // The reload that was on its way when the stream dropped proves nothing.
    release?.();
    await vi.advanceTimersByTimeAsync(10);
    expect(live.getSnapshot().resyncPending).toBe(true);

    await vi.advanceTimersByTimeAsync(1_000);
    expect(fake.latest().resumedFrom).toBe("r1");
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:02Z", replayed: 0 });
    await vi.advanceTimersByTimeAsync(10);
    expect(queryFn.mock.calls.length).toBe(calls + 1);
    release?.();
    await vi.advanceTimersByTimeAsync(10);
    expect(live.getSnapshot().resyncPending).toBe(false);
    unsubscribe();
  });

  it("shows a pending resync as overdue after 10 seconds without a successful reload", async () => {
    // The reload never lands: a slow or stuck read after a database failover.
    const queryFn = vi.fn(() => new Promise<InfiniteData<StatusOverview>>(() => {}));
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    fake.latest().emit("resync", { reason: "server_gap" }, "r1");
    expect(live.getSnapshot()).toMatchObject({ resyncPending: true, resyncOverdue: false });
    await vi.advanceTimersByTimeAsync(RESYNC_OVERDUE_MS - 1);
    expect(live.getSnapshot().resyncOverdue).toBe(false);
    // Another resync while the first is pending does not restart the wait.
    fake.latest().emit("resync", { reason: "server_gap" }, "r2");
    await vi.advanceTimersByTimeAsync(1);
    expect(live.getSnapshot()).toMatchObject({ resyncPending: true, resyncOverdue: true });
    unsubscribe();
  });

  it("shows a pending resync as overdue as soon as a reload fails, until one succeeds", async () => {
    let mode: "fail" | "ok" | "hang" = "fail";
    const queryFn = vi.fn(async () => {
      if (mode === "fail") throw new Error("unavailable");
      if (mode === "hang") await new Promise(() => {});
      return overview([row("up", 5, 7)]);
    });
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    fake.latest().emit("resync", { reason: "server_gap" }, "r1");
    await vi.advanceTimersByTimeAsync(10);
    expect(live.getSnapshot()).toMatchObject({ resyncPending: true, resyncOverdue: true });

    mode = "ok";
    await vi.advanceTimersByTimeAsync(1_000);
    expect(live.getSnapshot()).toMatchObject({ resyncPending: false, resyncOverdue: false });

    // A later resync gets its own wait, not what is left of the last one's.
    mode = "hang";
    await vi.advanceTimersByTimeAsync(RESYNC_OVERDUE_MS);
    fake.latest().emit("resync", { reason: "server_gap" }, "r2");
    await vi.advanceTimersByTimeAsync(10);
    expect(live.getSnapshot()).toMatchObject({ resyncPending: true, resyncOverdue: false });
    unsubscribe();
  });

  it("ends a resync once every shown status has been read again, taking a refusal as an answer", async () => {
    const queryFn = vi.fn(async () => overview([row("up", 5, 7)]));
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});
    // A label selector the API refuses (422): reading it again can never succeed, and it
    // shows no status from before the loss.
    const refused = new QueryObserver(client, {
      queryKey: monitoringKeys.statusOverview("tier", ""),
      queryFn: async (): Promise<InfiniteData<StatusOverview>> => {
        throw new ApiError(new Response(null, { status: 422 }), {
          type: "about:blank",
          title: "Unprocessable",
          status: 422,
          code: "validation_failed",
          detail: "every selector term must be key=value",
        });
      },
      staleTime: Infinity,
    });
    const stopRefused = refused.subscribe(() => {});

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    fake.latest().emit("resync", { reason: "server_gap" }, "r1");
    await vi.advanceTimersByTimeAsync(10);
    expect(live.getSnapshot().resyncPending).toBe(false);
    stopRefused();
    unsubscribe();
  });

  it.each([408, 429, 503])(
    "does not take a read answered %i, which may work next time, for a reload",
    async (status) => {
      client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
      const observer = new QueryObserver(client, {
        queryKey: OVERVIEW_KEY,
        queryFn: async (): Promise<InfiniteData<StatusOverview>> => {
          throw new ApiError(new Response(null, { status }), undefined);
        },
        staleTime: Infinity,
      });
      const unsubscribe = observer.subscribe(() => {});
      live.acquire();
      fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
      fake.latest().emit("resync", { reason: "server_gap" }, "r1");
      await vi.advanceTimersByTimeAsync(10);
      expect(live.getSnapshot().resyncPending).toBe(true);
      unsubscribe();
    },
  );

  it("does not take an event that lands during the reload for the reload", async () => {
    let fail: (() => void) | undefined;
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn: () =>
        new Promise<InfiniteData<StatusOverview>>((_, reject) => {
          fail = () => reject(new ApiError(new Response(null, { status: 503 }), undefined));
        }),
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    fake.latest().emit("resync", { reason: "server_gap" }, "r1");
    await vi.advanceTimersByTimeAsync(10);
    // A change arrives while the reload is on its way: written into the read, it is no read.
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    expect(shownRow(client)?.status).toBe("down");
    fail?.();
    await vi.advanceTimersByTimeAsync(10);
    expect(live.getSnapshot().resyncPending).toBe(true);
    unsubscribe();
  });

  it("does not take a read that never left (offline) for a reload", async () => {
    const queryFn = vi.fn(async () => overview([row("up", 5, 7)]));
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    const calls = queryFn.mock.calls.length;

    // The browser says it is offline: the reload is paused, and its promise settles at once.
    onlineManager.setOnline(false);
    try {
      fake.latest().emit("resync", { reason: "server_gap" }, "r1");
      await vi.advanceTimersByTimeAsync(10);
      expect(queryFn.mock.calls.length).toBe(calls);
      expect(live.getSnapshot()).toMatchObject({ resyncPending: true, resyncOverdue: true });
    } finally {
      onlineManager.setOnline(true);
    }
    await vi.advanceTimersByTimeAsync(1_000);
    expect(queryFn.mock.calls.length).toBeGreaterThan(calls);
    expect(live.getSnapshot().resyncPending).toBe(false);
    unsubscribe();
  });

  it("keeps an event from passing for a read: the read time stays the read's", () => {
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const readAt = client.getQueryState(OVERVIEW_KEY)?.dataUpdatedAt;
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    vi.advanceTimersByTime(5_000);
    fake.latest().emit("status", change("c2", "down", 9, 6), "c2");
    expect(shownRow(client)?.status).toBe("down");
    expect(client.getQueryState(OVERVIEW_KEY)?.dataUpdatedAt).toBe(readAt);
  });

  it("drops the status reads no page shows on a resync, so none is shown later from before it", async () => {
    const queryFn = vi.fn(async () => overview([row("up", 5, 7)]));
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});
    // A stream's page the operator left: nothing shows it now.
    const hidden = monitoringKeys.channelStatus(CHANNEL);
    client.setQueryData(hidden, { id: CHANNEL });
    // Not a status read: a resync has nothing to say about it.
    client.setQueryData(monitoringKeys.channel(CHANNEL), { id: CHANNEL });

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(10);
    fake.latest().emit("resync", { reason: "too_old" }, "r1");
    await vi.advanceTimersByTimeAsync(10);

    expect(client.getQueryState(hidden)).toBeUndefined();
    expect(client.getQueryData(monitoringKeys.channel(CHANNEL))).toEqual({ id: CHANNEL });
    // The page on screen keeps its data and reloads it.
    expect(client.getQueryData(OVERVIEW_KEY)).toBeDefined();
    expect(live.getSnapshot().resyncPending).toBe(false);
    unsubscribe();
  });

  it("says what is shown is complete as of the last proof, held while a resync is pending", async () => {
    let mode: "ok" | "fail" = "ok";
    const queryFn = vi.fn(async () => {
      if (mode === "fail") throw new Error("unavailable");
      return overview([row("up", 5, 7)]);
    });
    client.setQueryData(OVERVIEW_KEY, overview([row("up", 5, 7)]));
    const observer = new QueryObserver(client, {
      queryKey: OVERVIEW_KEY,
      queryFn,
      staleTime: Infinity,
    });
    const unsubscribe = observer.subscribe(() => {});

    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    await vi.advanceTimersByTimeAsync(5_000);
    fake.latest().emit("heartbeat", { live_as_of: "2027-01-15T08:00:05Z" }, "h1");
    const proven = Date.now();
    expect(live.getSnapshot().asOf).toBe(proven);

    mode = "fail";
    await vi.advanceTimersByTimeAsync(5_000);
    fake.latest().emit("resync", { reason: "server_gap" }, "r1");
    await vi.advanceTimersByTimeAsync(10);
    fake.latest().emit("heartbeat", { live_as_of: "2027-01-15T08:00:12Z" }, "h2");
    const laterProof = Date.now();
    // The stream is live, but what is shown misses what the resync lost.
    expect(live.getSnapshot()).toMatchObject({
      asOf: proven,
      lastLiveAt: laterProof,
      resyncPending: true,
    });

    mode = "ok";
    await vi.advanceTimersByTimeAsync(1_000);
    expect(live.getSnapshot().resyncPending).toBe(false);
    // Complete as of the reload that landed.
    expect(live.getSnapshot().asOf).toBeGreaterThan(laterProof);
    unsubscribe();
  });

  it("says whether a page follows the stream, apart from whether it is open", () => {
    expect(live.getSnapshot().following).toBe(false);
    const release = live.acquire();
    expect(live.getSnapshot().following).toBe(true);
    release();
    // Kept open for the next page, but no page shows its state now.
    expect(live.getSnapshot()).toMatchObject({ following: false, connection: "connecting" });
  });

  it("turns stale when the server's view stops moving for 30 seconds", () => {
    live.acquire();
    const source = fake.latest();
    source.emit("ready", { live_from: "2027-01-15T07:59:58Z", replayed: 0 }, "c0");
    expect(live.getSnapshot()).toMatchObject({ stale: false, liveAsOf: "2027-01-15T07:59:58Z" });

    vi.advanceTimersByTime(15_000);
    source.emit("heartbeat", { live_as_of: "2027-01-15T08:00:10Z" }, "h1");
    // The next heartbeat says the server has heard nothing new: no proof it is live.
    vi.advanceTimersByTime(15_000);
    source.emit("heartbeat", { live_as_of: "2027-01-15T08:00:10Z" }, "h2");
    vi.advanceTimersByTime(STALE_AFTER_MS - 15_000);
    expect(live.getSnapshot().stale).toBe(false);
    // Checked every second.
    vi.advanceTimersByTime(1_000);
    expect(live.getSnapshot()).toMatchObject({ stale: true, silent: false });

    source.emit("heartbeat", { live_as_of: "2027-01-15T08:00:40Z" }, "h3");
    expect(live.getSnapshot().stale).toBe(false);
  });

  it("turns stale when nothing proves the stream live, with or without a connection", () => {
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    vi.advanceTimersByTime(STALE_AFTER_MS);
    expect(live.getSnapshot().stale).toBe(false);
    vi.advanceTimersByTime(1_000);
    expect(live.getSnapshot()).toMatchObject({ stale: true, connection: "open" });

    fake.latest().fail();
    expect(live.getSnapshot()).toMatchObject({ stale: true, connection: "reconnecting" });
  });

  it("reopens a stream that has gone silent, from its cursor", () => {
    live.acquire();
    const first = fake.latest();
    first.emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    vi.advanceTimersByTime(15_000);
    first.emit("heartbeat", { live_as_of: "2027-01-15T08:00:15Z" }, "h1");

    // A half-open connection (a Wi-Fi roam, a load balancer that forgot it): no error, and
    // nothing arrives, not even the heartbeat due every 15 s.
    vi.advanceTimersByTime(20_000);
    expect(live.getSnapshot().silent).toBe(false);
    vi.advanceTimersByTime(1_000);
    expect(live.getSnapshot()).toMatchObject({ silent: true, connection: "open" });
    vi.advanceTimersByTime(SILENT_RECONNECT_MS - 21_000 - 1);
    expect(first.closed).toBe(false);
    vi.advanceTimersByTime(1);
    expect(first.closed).toBe(true);
    expect(live.getSnapshot()).toMatchObject({ connection: "reconnecting", silent: false });

    vi.advanceTimersByTime(1_000);
    expect(fake.latest()).not.toBe(first);
    expect(fake.latest().resumedFrom).toBe("h1");
  });

  it("takes a ready as proof only when its view is newer than any seen", () => {
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    vi.advanceTimersByTime(15_000);
    fake.latest().emit("heartbeat", { live_as_of: "2027-01-15T08:00:15Z" }, "h1");
    vi.advanceTimersByTime(5_000);
    fake.latest().fail();
    vi.advanceTimersByTime(1_000);
    // A replica whose own view stopped earlier: its stream opens, but proves nothing new.
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:05Z", replayed: 0 });
    expect(live.getSnapshot().connection).toBe("open");

    vi.advanceTimersByTime(24_000);
    expect(live.getSnapshot().stale).toBe(false);
    vi.advanceTimersByTime(1_000);
    expect(live.getSnapshot().stale).toBe(true);
  });

  it("counts time asleep, checking again as soon as the page is shown", () => {
    live.acquire();
    const first = fake.latest();
    first.emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    // The laptop slept for a minute: no timer ran, but the clock moved on.
    vi.setSystemTime(Date.now() + 60_000);
    expect(live.getSnapshot().stale).toBe(false);

    document.dispatchEvent(new Event("visibilitychange"));
    expect(live.getSnapshot().stale).toBe(true);
    // Nothing came all that time: the connection is not trusted, a new one resumes.
    expect(first.closed).toBe(true);
  });

  it("checks again as soon as the network is back", () => {
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    vi.setSystemTime(Date.now() + 31_000);
    window.dispatchEvent(new Event("online"));
    expect(live.getSnapshot().stale).toBe(true);
  });

  it("stops listening for the page and the network once it stops, and starts again", () => {
    const watching = new Set<() => void>();
    live.stop();
    live = new LiveEvents({
      queryClient: client,
      createSource: fake.create,
      random: () => 1,
      watchWakeups: (check) => {
        watching.add(check);
        return () => watching.delete(check);
      },
    });
    live.acquire();
    fake.latest().emit("ready", { live_from: "2027-01-15T08:00:00Z", replayed: 0 }, "c0");
    expect(watching.size).toBe(1);
    live.stop();
    expect(watching.size).toBe(0);
    expect(vi.getTimerCount()).toBe(0);
    expect(live.getSnapshot()).toMatchObject({ connection: "idle", stale: false });
    live.acquire();
    expect(watching.size).toBe(1);
  });

  it("is stale when the first connection never opens", () => {
    live.acquire();
    expect(live.getSnapshot()).toMatchObject({ stale: false, connection: "connecting" });
    fake.latest().fail();
    vi.advanceTimersByTime(STALE_AFTER_MS + 1_000);
    expect(live.getSnapshot().stale).toBe(true);
  });
});
