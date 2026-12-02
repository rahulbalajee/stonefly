import { type InfiniteData, InfiniteQueryObserver, QueryClient } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import { json } from "@/test/render";
import {
  type ApiClient,
  type ChannelOverview,
  createApiClient,
  type StatusOverview,
} from "./client";
import {
  HISTORY_REFRESH_MS,
  pollsQuery,
  samplesQuery,
  statusChangesQuery,
  statusOverviewQuery,
} from "./status";

function page(status: ChannelOverview["status"], version: number): StatusOverview {
  return {
    as_of: "2027-01-15T08:00:00Z",
    counts: {
      up: status === "up" ? 1 : 0,
      degraded: 0,
      down: status === "down" ? 1 : 0,
      unknown: 0,
    },
    strip_start: "2027-01-15T07:01:00Z",
    strip_provisional_from: "2027-01-15T07:56:00Z",
    items: [
      {
        id: "c1",
        name: "Example Sports 1",
        labels: {},
        status,
        version,
        reason: "primary: x",
        advisory_count: 0,
        endpoints: [],
      },
    ],
    next_cursor: null,
  };
}

describe("the status change history and the request logs", () => {
  type Observe = (
    client: QueryClient,
    api: ApiClient,
  ) => { subscribe: (f: () => void) => () => void };
  const observe: [string, Observe][] = [
    [
      "status changes",
      (client, api) => new InfiniteQueryObserver(client, statusChangesQuery(api, "e1")),
    ],
    ["reload rounds", (client, api) => new InfiniteQueryObserver(client, pollsQuery(api, "e1"))],
    [
      "segment downloads",
      (client, api) => new InfiniteQueryObserver(client, samplesQuery(api, "e1")),
    ],
  ];
  it.each(observe)(
    "read the %s again on a beat, so a page left open for days stays right",
    async (_, start) => {
      vi.useFakeTimers();
      try {
        let reads = 0;
        const api = createApiClient({
          baseUrl: "http://stonefly.test",
          fetch: async () => {
            reads += 1;
            return json({ items: [], next_cursor: null });
          },
        });
        const client = new QueryClient();
        const observer = start(client, api);
        const unsubscribe = observer.subscribe(() => {});
        await vi.advanceTimersByTimeAsync(10);
        expect(reads).toBe(1);
        await vi.advanceTimersByTimeAsync(HISTORY_REFRESH_MS);
        expect(reads).toBe(2);
        unsubscribe();
        client.clear();
      } finally {
        vi.useRealTimers();
      }
    },
  );
});

describe("the overview query", () => {
  it("never lets a read take back a newer view the stream applied", async () => {
    const api = createApiClient({
      baseUrl: "http://stonefly.test",
      fetch: async () => json(page("up", 5)),
    });
    const client = new QueryClient();
    const options = statusOverviewQuery(api, "", []);
    // The stream applied version 6 (down) while the read of version 5 was on its way.
    client.setQueryData(options.queryKey, {
      pages: [page("down", 6)],
      pageParams: [undefined],
    } satisfies InfiniteData<StatusOverview, string | undefined>);
    await client.fetchInfiniteQuery({ ...options, staleTime: 0 });
    const shown = client.getQueryData(options.queryKey);
    expect(shown?.pages[0]?.items[0]).toMatchObject({ status: "down", version: 6 });
    expect(shown?.pages[0]?.counts).toMatchObject({ up: 0, down: 1 });
  });
});
