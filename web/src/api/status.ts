/**
 * Queries for the status reads: the overview, a stream's status, an endpoint's status. Each
 * merges a read into what it shows by version (`live-cache.ts`), so a read that left before an
 * event and lands after it never takes the event's newer view back.
 */

import { type InfiniteData, infiniteQueryOptions, queryOptions } from "@tanstack/react-query";
import type { ApiClient, ChannelStatus, EndpointStatus, Status, StatusOverview } from "./client";
import { unwrap } from "./client";
import { mergeChannelStatus, mergeEndpointStatus, mergeOverview } from "./live-cache";
import { LIST_PAGE_SIZE, monitoringKeys } from "./monitoring";

type Overview = InfiniteData<StatusOverview, string | undefined>;

/**
 * Strips, lag and speed move every minute and come with reads only; statuses move live. So
 * the overview is read again on this beat, and the event stream does the rest.
 */
export const OVERVIEW_REFRESH_MS = 30_000;
/** The checks and their evidence behind a stream's status, read again on this beat. */
export const DETAIL_REFRESH_MS = 15_000;

export const STATUSES: readonly Status[] = ["down", "degraded", "up", "unknown"];

export const statusOverviewQuery = (
  api: ApiClient,
  labels: string,
  statuses: readonly Status[],
) => {
  const status = statuses.join(",");
  return infiniteQueryOptions({
    queryKey: monitoringKeys.statusOverview(labels, status),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/status", {
          params: {
            query: {
              limit: LIST_PAGE_SIZE,
              ...(labels === "" ? {} : { labels }),
              ...(status === "" ? {} : { status }),
              ...(pageParam === undefined ? {} : { cursor: pageParam }),
            },
          },
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
    structuralSharing: (shown: unknown, fresh: unknown) =>
      mergeOverview(shown as Overview | undefined, fresh as Overview),
    refetchInterval: OVERVIEW_REFRESH_MS,
  });
};

export const channelStatusQuery = (api: ApiClient, id: string) =>
  queryOptions({
    queryKey: monitoringKeys.channelStatus(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/api/v1/channels/{id}/status", { params: { path: { id } }, signal })),
    structuralSharing: (shown: unknown, fresh: unknown) =>
      mergeChannelStatus(shown as ChannelStatus | undefined, fresh as ChannelStatus),
    refetchInterval: DETAIL_REFRESH_MS,
  });

export const endpointStatusQuery = (api: ApiClient, id: string) =>
  queryOptions({
    queryKey: monitoringKeys.endpointStatus(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/api/v1/endpoints/{id}/status", { params: { path: { id } }, signal })),
    structuralSharing: (shown: unknown, fresh: unknown) =>
      mergeEndpointStatus(shown as EndpointStatus | undefined, fresh as EndpointStatus),
    refetchInterval: DETAIL_REFRESH_MS,
  });
