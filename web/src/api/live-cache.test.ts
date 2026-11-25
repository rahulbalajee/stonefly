import type { InfiniteData } from "@tanstack/react-query";
import { describe, expect, it } from "vitest";
import type {
  ChannelOverview,
  ChannelStatus,
  EndpointStatus,
  StatusChange,
  StatusChangePage,
  StatusOverview,
} from "./client";
import {
  applyChannelEvent,
  applyStatusEvent,
  applyToChannelStatus,
  applyToEndpointStatus,
  mergeChannelStatus,
  mergeEndpointStatus,
  mergeOverview,
  prependChange,
} from "./live-cache";

const CHANNEL = "0000000c-0000-4000-8000-000000000001";
const PRIMARY = "0000000e-0000-4000-8000-000000000002";
const BACKUP = "0000000e-0000-4000-8000-000000000003";

function channelRow(overrides: Partial<ChannelOverview> = {}): ChannelOverview {
  return {
    id: CHANNEL,
    name: "Example Sports 1",
    labels: {},
    status: "up",
    since: "2027-01-15T07:00:00Z",
    version: 5,
    reason: "primary: all checks pass",
    endpoints: [
      {
        id: PRIMARY,
        name: "primary",
        enabled: true,
        status: "up",
        reason: "all checks pass",
        since: "2027-01-15T07:00:00Z",
        version: 7,
        strip: [],
      },
      {
        id: BACKUP,
        name: "backup",
        enabled: true,
        status: "up",
        reason: "all checks pass",
        since: "2027-01-15T07:00:00Z",
        version: 3,
        strip: [],
      },
    ],
    ...overrides,
  };
}

function overview(items: ChannelOverview[]): InfiniteData<StatusOverview, string | undefined> {
  return {
    pages: [
      {
        as_of: "2027-01-15T08:00:00Z",
        counts: { up: items.length, degraded: 0, down: 0, unknown: 0 },
        strip_start: "2027-01-15T07:01:00Z",
        strip_provisional_from: "2027-01-15T07:56:00Z",
        items,
        next_cursor: null,
      },
    ],
    pageParams: [undefined],
  };
}

function statusEvent(
  endpoint: { status: "up" | "degraded" | "down" | "unknown"; version: number; reason: string },
  channel: { status: "up" | "degraded" | "down" | "unknown"; version: number },
  id = "01940000-0000-7000-8000-000000000001",
) {
  return {
    id,
    endpoint_id: PRIMARY,
    channel_id: CHANNEL,
    from: "up" as const,
    to: endpoint.status,
    at: "2027-01-15T08:00:05Z",
    reason: endpoint.reason,
    source: "ingest" as const,
    recorded_at: "2027-01-15T08:00:06Z",
    endpoint: { ...endpoint, since: "2027-01-15T08:00:05Z" },
    channel: { ...channel, since: "2027-01-15T08:00:05Z" },
  };
}

describe("a status event in the overview", () => {
  it("applies newer views, moves the counts and explains the channel by its worst endpoint", () => {
    const applied = applyStatusEvent(
      overview([channelRow()]),
      statusEvent(
        { status: "down", version: 8, reason: "playlist_stalled: no new segment for 24 s" },
        { status: "down", version: 6 },
      ),
    );
    const row = applied.data.pages[0]?.items[0];
    expect(row?.status).toBe("down");
    expect(row?.version).toBe(6);
    expect(row?.reason).toBe("primary: playlist_stalled: no new segment for 24 s");
    expect(row?.endpoints[0]).toMatchObject({ status: "down", version: 8 });
    expect(applied.data.pages[0]?.counts).toEqual({ up: 0, degraded: 0, down: 1, unknown: 0 });
    expect(applied.found).toBe(true);
    expect(applied.moves).toEqual([
      { channelId: CHANNEL, name: "Example Sports 1", from: "up", to: "down" },
    ]);
  });

  it("ignores views no newer than the ones shown, each on its own version", () => {
    const shown = overview([channelRow()]);
    // Read before the overview: both views are older.
    const older = applyStatusEvent(
      shown,
      statusEvent({ status: "down", version: 7, reason: "late" }, { status: "down", version: 5 }),
    );
    expect(older.data).toBe(shown);
    expect(older.moves).toEqual([]);

    // The endpoint's view is newer, the channel's is not: only the endpoint moves.
    const mixed = applyStatusEvent(
      shown,
      statusEvent(
        { status: "degraded", version: 9, reason: "segment_slow: 1.4x" },
        { status: "degraded", version: 4 },
      ),
    );
    const row = mixed.data.pages[0]?.items[0];
    expect(row?.status).toBe("up");
    expect(row?.endpoints[0]?.status).toBe("degraded");
    expect(mixed.moves).toEqual([]);
  });

  it("says when the channel is not on any loaded page, so the counts are refreshed", () => {
    const applied = applyStatusEvent(
      overview([]),
      statusEvent({ status: "down", version: 8, reason: "x" }, { status: "down", version: 6 }),
    );
    expect(applied.found).toBe(false);
  });

  it("takes a row without the event's endpoint as not found: it was read before the endpoint was added", () => {
    const withoutPrimary = channelRow({
      endpoints: channelRow().endpoints.filter((e) => e.id !== PRIMARY),
    });
    const applied = applyStatusEvent(
      overview([withoutPrimary]),
      statusEvent({ status: "down", version: 8, reason: "x" }, { status: "down", version: 6 }),
    );
    expect(applied.found).toBe(false);
    // The channel's own view still applies: it is newer, whatever the endpoints say.
    expect(applied.data.pages[0]?.items[0]).toMatchObject({ status: "down", version: 6 });

    const status = channelStatus();
    const detail = applyToChannelStatus(
      { ...status, endpoints: status.endpoints.filter((e) => e.id !== PRIMARY) },
      statusEvent({ status: "down", version: 8, reason: "x" }, { status: "down", version: 6 }),
    );
    expect(detail.found).toBe(false);
  });
});

describe("a channel event in the overview", () => {
  it("applies the channel's newer view after an endpoint is deleted", () => {
    const shown = overview([channelRow({ status: "down", version: 6 })]);
    shown.pages[0] = {
      ...(shown.pages[0] as StatusOverview),
      counts: { up: 0, degraded: 0, down: 1, unknown: 0 },
    };
    const applied = applyChannelEvent(shown, {
      id: "01940000-0000-7000-8000-000000000009",
      channel_id: CHANNEL,
      endpoint_id: BACKUP,
      from: "down",
      to: "up",
      at: "2027-01-15T08:01:00Z",
      cause: "endpoint_deleted",
      recorded_at: "2027-01-15T08:01:00Z",
      channel: { status: "up", version: 7, since: "2027-01-15T08:01:00Z" },
    });
    expect(applied.data.pages[0]?.items[0]).toMatchObject({ status: "up", version: 7 });
    expect(applied.data.pages[0]?.counts).toEqual({ up: 1, degraded: 0, down: 0, unknown: 0 });
  });
});

describe("a read landing after newer events", () => {
  it("keeps every view newer than the read's, and the counts that go with them", () => {
    const live = applyStatusEvent(
      overview([channelRow()]),
      statusEvent({ status: "down", version: 8, reason: "x: y" }, { status: "down", version: 6 }),
    ).data;
    // The read was taken before the change: everything in it is older.
    const read = overview([
      channelRow({ endpoints: channelRow().endpoints.map((e) => ({ ...e, strip: ["up"] })) }),
    ]);
    const merged = mergeOverview(live, read);
    const row = merged.pages[0]?.items[0];
    expect(row).toMatchObject({ status: "down", version: 6, reason: "primary: x: y" });
    expect(row?.endpoints[0]).toMatchObject({ status: "down", version: 8, strip: ["up"] });
    expect(merged.pages[0]?.counts).toEqual({ up: 0, degraded: 0, down: 1, unknown: 0 });
  });

  it("takes the read whole when it is as new or newer", () => {
    const shown = overview([channelRow()]);
    const read = overview([channelRow({ status: "degraded", version: 6, reason: "backup: slow" })]);
    const merged = mergeOverview(shown, read);
    expect(merged.pages[0]?.items[0]).toMatchObject({ status: "degraded", reason: "backup: slow" });
    expect(merged.pages[0]?.counts).toEqual(read.pages[0]?.counts);
    expect(mergeOverview(undefined, read)).toBe(read);
  });
});

function channelStatus(overrides: Partial<ChannelStatus> = {}): ChannelStatus {
  const row = channelRow();
  return {
    id: row.id,
    name: row.name,
    labels: {},
    status: row.status,
    since: row.since ?? null,
    version: row.version,
    reason: row.reason,
    endpoints: row.endpoints.map((e) => ({
      id: e.id,
      channel_id: CHANNEL,
      name: e.name,
      enabled: true,
      status: e.status,
      reason: e.reason,
      since: e.since ?? null,
      version: e.version,
      checks: [],
      assignment: {},
    })),
    ...overrides,
  };
}

describe("a stream's own status", () => {
  it("applies newer views and keeps them over an older read", () => {
    const event = statusEvent(
      { status: "down", version: 8, reason: "manifest_unreachable: 404" },
      { status: "down", version: 6 },
    );
    const live = applyToChannelStatus(channelStatus(), event);
    expect(live.data).toMatchObject({
      status: "down",
      reason: "primary: manifest_unreachable: 404",
    });
    expect(live.moves).toEqual([
      { channelId: CHANNEL, name: "Example Sports 1", from: "up", to: "down" },
    ]);
    expect(applyToChannelStatus(live.data, event).data).toBe(live.data);
    const merged = mergeChannelStatus(live.data, channelStatus());
    expect(merged.status).toBe("down");
    expect(merged.endpoints[0]?.status).toBe("down");
  });

  it("applies to one endpoint's status the same way", () => {
    const endpoint: EndpointStatus = {
      ...(channelStatus().endpoints[0] as EndpointStatus),
      newest_poll: null,
    };
    const event = statusEvent(
      { status: "down", version: 8, reason: "r" },
      { status: "down", version: 6 },
    );
    const live = applyToEndpointStatus(endpoint, event);
    expect(live).toMatchObject({ status: "down", reason: "r", version: 8 });
    expect(
      applyToEndpointStatus(
        live,
        statusEvent({ status: "up", version: 7, reason: "old" }, { status: "up", version: 5 }),
      ),
    ).toBe(live);
    expect(mergeEndpointStatus(live, endpoint)).toMatchObject({ status: "down", version: 8 });
  });
});

describe("the status change history", () => {
  const change = (id: string, at: string): StatusChange => ({
    id,
    endpoint_id: PRIMARY,
    channel_id: CHANNEL,
    from: "up",
    to: "down",
    at,
    reason: "r",
    source: "ingest",
    recorded_at: at,
  });
  const history: InfiniteData<StatusChangePage, string | undefined> = {
    pages: [{ items: [change("b", "2027-01-15T08:00:00Z")], next_cursor: null }],
    pageParams: [undefined],
  };

  it("takes every change it has not got, newest first, even one older than a shown view", () => {
    const next = prependChange(history, change("c", "2027-01-15T08:05:00Z"), 20);
    expect(next.pages[0]?.items.map((c) => c.id)).toEqual(["c", "b"]);
    const replayed = prependChange(next, change("a", "2027-01-15T07:55:00Z"), 20);
    expect(replayed.pages[0]?.items.map((c) => c.id)).toEqual(["c", "b", "a"]);
    expect(prependChange(replayed, change("b", "2027-01-15T08:00:00Z"), 20)).toBe(replayed);
  });

  it("keeps the first page to a page's size, so a page left open does not grow", () => {
    const full: InfiniteData<StatusChangePage, string | undefined> = {
      pages: [
        {
          items: [
            change("c", "2027-01-15T08:02:00Z"),
            change("b", "2027-01-15T08:01:00Z"),
            change("a", "2027-01-15T08:00:00Z"),
          ],
          next_cursor: "a",
        },
      ],
      pageParams: [undefined],
    };
    const next = prependChange(full, change("d", "2027-01-15T08:03:00Z"), 3);
    expect(next.pages[0]?.items.map((c) => c.id)).toEqual(["d", "c", "b"]);
    // Older than the whole page: it belongs further down, read with the next page.
    expect(prependChange(full, change("z", "2027-01-15T07:00:00Z"), 3)).toBe(full);
  });
});
