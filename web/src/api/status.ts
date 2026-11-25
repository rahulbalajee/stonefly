/**
 * Queries for the status reads: the overview, a stream's status, an endpoint's status. Each
 * merges a read into what it shows by version (`live-cache.ts`), so a read that left before an
 * event and lands after it never takes the event's newer view back.
 */

import { type InfiniteData, infiniteQueryOptions, queryOptions } from "@tanstack/react-query";
import type {
  ApiClient,
  ChannelStatus,
  EndpointStatus,
  Status,
  StatusOverview,
  TimelineResolution,
} from "./client";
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

/** What needs an operator's eye: every status but up. */
export const ATTENTION_STATUSES: readonly Status[] = ["down", "degraded", "unknown"];
/**
 * The most streams the "Needs attention" section holds. It is normally a handful; past this
 * the counts tell the scale (a fleet-wide outage, or every agent gone), and the section says
 * it shows only the first ones.
 */
export const ATTENTION_CAP = 100;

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

/**
 * Every stream that is down, degraded or unknown, through the API's own status filter: every
 * page of it in one read, up to `ATTENTION_CAP`, so the 30 s read and a resync's reload bring
 * the whole set back at once. Kept in the shape of a paged overview, under the overview keys,
 * so events apply to it like to the list.
 */
export const attentionQuery = (api: ApiClient, labels: string) =>
  queryOptions({
    queryKey: monitoringKeys.attentionOverview(labels),
    queryFn: async ({ signal }): Promise<Overview> => {
      const status = ATTENTION_STATUSES.join(",");
      const pages: StatusOverview[] = [];
      const pageParams: (string | undefined)[] = [];
      let cursor: string | undefined;
      let loaded = 0;
      do {
        const page = unwrap(
          await api.GET("/api/v1/status", {
            params: {
              query: {
                limit: LIST_PAGE_SIZE,
                status,
                ...(labels === "" ? {} : { labels }),
                ...(cursor === undefined ? {} : { cursor }),
              },
            },
            signal,
          }),
        );
        pages.push(page);
        pageParams.push(cursor);
        loaded += page.items.length;
        cursor = page.next_cursor ?? undefined;
      } while (cursor !== undefined && loaded < ATTENTION_CAP);
      return { pages, pageParams };
    },
    structuralSharing: (shown: unknown, fresh: unknown) =>
      mergeOverview(shown as Overview | undefined, fresh as Overview),
    refetchInterval: OVERVIEW_REFRESH_MS,
  });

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

/** What each timeline resolution covers (the API's default span) and how often it moves. */
export const RESOLUTIONS: Readonly<
  Record<
    TimelineResolution,
    { label: string; span: string; cellMs: number | null; refetchMs: number }
  >
> = {
  poll: { label: "Rounds", span: "last 30 minutes", cellMs: null, refetchMs: 15_000 },
  minute: { label: "Minutes", span: "last 24 hours", cellMs: 60_000, refetchMs: 60_000 },
  hour: { label: "Hours", span: "last 7 days", cellMs: 3_600_000, refetchMs: 300_000 },
};

export const timelineQuery = (api: ApiClient, endpointId: string, resolution: TimelineResolution) =>
  queryOptions({
    queryKey: monitoringKeys.timeline(endpointId, resolution),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/api/v1/endpoints/{id}/timeline", {
          params: { path: { id: endpointId }, query: { resolution } },
          signal,
        }),
      ),
    refetchInterval: RESOLUTIONS[resolution].refetchMs,
  });

/** Pages of history an operator reads a screen at a time. */
export const HISTORY_PAGE_SIZE = 20;
/**
 * The status changes are read again on this beat. Live changes go to the top of the first
 * page, which is kept to a page's size; the read puts back what that trimmed and anything
 * the paging moved, so a page left open for days stays both bounded and right.
 */
export const HISTORY_REFRESH_MS = 60_000;

function historyParams(endpointId: string, cursor: string | undefined) {
  return {
    path: { id: endpointId },
    query: { limit: HISTORY_PAGE_SIZE, ...(cursor === undefined ? {} : { cursor }) },
  };
}

export const statusChangesQuery = (api: ApiClient, endpointId: string) =>
  infiniteQueryOptions({
    queryKey: monitoringKeys.statusChanges(endpointId),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/endpoints/{id}/status-changes", {
          params: historyParams(endpointId, pageParam),
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
    refetchInterval: HISTORY_REFRESH_MS,
  });

/** The request log's reload rounds, newest first. */
export const pollsQuery = (api: ApiClient, endpointId: string) =>
  infiniteQueryOptions({
    queryKey: monitoringKeys.polls(endpointId),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/endpoints/{id}/polls", {
          params: historyParams(endpointId, pageParam),
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
  });

/** The request log's timed segment downloads, newest first. */
export const samplesQuery = (api: ApiClient, endpointId: string) =>
  infiniteQueryOptions({
    queryKey: monitoringKeys.samples(endpointId),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/endpoints/{id}/samples", {
          params: historyParams(endpointId, pageParam),
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
  });
