import { type InfiniteData, QueryClient } from "@tanstack/react-query";
import { describe, expect, it } from "vitest";
import { json } from "@/test/render";
import { type ChannelOverview, createApiClient, type StatusOverview } from "./client";
import { statusOverviewQuery } from "./status";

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
        endpoints: [],
      },
    ],
    next_cursor: null,
  };
}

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
