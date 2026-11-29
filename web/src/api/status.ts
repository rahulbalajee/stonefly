/**
 * Queries for the status reads: the overview, a stream's status, an endpoint's status. Each
 * merges a read into what it shows by version (`live-cache.ts`), so a read that left before an
 * event and lands after it never takes the event's newer view back.
 */

import { type InfiniteData, infiniteQueryOptions, queryOptions } from "@tanstack/react-query";
import type {
  ApiClient,
  ChannelOverview,
  ChannelStatus,
  Status,
  StatusOverview,
  TimelineResolution,
} from "./client";
import { unwrap } from "./client";
import { mergeChannelStatus, mergeOverview } from "./live-cache";
import { LIST_PAGE_SIZE, monitoringKeys } from "./monitoring";
import { STATUS_READ } from "./queries";

type Overview = InfiniteData<StatusOverview, string | undefined>;

/**
 * Strips, lag and speed move every minute and come with reads only; statuses move live. So
 * the overview is read again on this beat, and the event stream does the rest.
 */
export const OVERVIEW_REFRESH_MS = 30_000;
/** The checks and their evidence behind a stream's status, read again on this beat. */
export const DETAIL_REFRESH_MS = 15_000;

export const STATUSES: readonly Status[] = ["down", "degraded", "up", "unknown"];

/** What needs an operator's eye: every status but up, worst first. */
export const ATTENTION_STATUSES: readonly Status[] = ["down", "degraded", "unknown"];
/**
 * The most streams the "Needs attention" section holds. It is normally a handful; past this
 * the counts tell the scale (a fleet-wide outage, or every agent gone), and the section says
 * it shows only the first ones.
 */
export const ATTENTION_CAP = 100;

/**
 * The streams that need attention as read, worst status first, and the statuses the read
 * holds every stream of. The cap leaves out the rest of the status it stops in, and each
 * later status that has any stream at all.
 */
export type AttentionOverview = Overview & { complete: readonly Status[] };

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
    ...STATUS_READ,
  });
};

/**
 * Every stream that is down, degraded or unknown, up to `ATTENTION_CAP`, worst status first:
 * the down ones to their last page, then the degraded ones, then the unknown ones, each through
 * the API's own status filter. The API pages in creation order and has no order by status, so
 * one read of the three together would fill the cap with the oldest streams: with every agent
 * gone, a hundred unknown streams would push out a newer one that is really down.
 *
 * Every page in one read, so the 30 s read and a resync's reload bring the whole set back at
 * once. Kept in the shape of a paged overview, under the overview keys, so events apply to it
 * like to the list; the merge and the events copy the rest of the read, `complete` with it.
 */
export const attentionQuery = (api: ApiClient, labels: string) =>
  queryOptions({
    queryKey: monitoringKeys.attentionOverview(labels),
    queryFn: async ({ signal }): Promise<AttentionOverview> => {
      const pages: StatusOverview[] = [];
      const pageParams: (string | undefined)[] = [];
      const complete: Status[] = [];
      let loaded = 0;
      for (const status of ATTENTION_STATUSES) {
        // Each page counts every status, whatever its filter: one counted at none needs no
        // read, which keeps a healthy fleet at one request. Down is always read.
        if (pages.at(-1)?.counts[status] === 0) {
          complete.push(status);
          continue;
        }
        // Left out by the cap, and not complete: the section says more need attention.
        if (loaded >= ATTENTION_CAP) continue;
        let cursor: string | undefined;
        do {
          const page = unwrap(
            await api.GET("/api/v1/status", {
              params: {
                query: {
                  // Never past the cap, so a status that fits ends on its own last page.
                  limit: Math.min(LIST_PAGE_SIZE, ATTENTION_CAP - loaded),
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
        if (cursor === undefined) complete.push(status);
      }
      return { pages: oncePerStream(pages), pageParams, complete };
    },
    structuralSharing: (shown: unknown, fresh: unknown) =>
      mergeOverview(shown as AttentionOverview | undefined, fresh as AttentionOverview),
    refetchInterval: OVERVIEW_REFRESH_MS,
    ...STATUS_READ,
  });

/**
 * Each stream once, at its newest view. The statuses are read one after another, so a stream
 * whose status moves between two of those reads comes back from both (and the table keys its
 * rows by stream).
 */
function oncePerStream(pages: readonly StatusOverview[]): StatusOverview[] {
  const newest = new Map<string, ChannelOverview>();
  for (const page of pages) {
    for (const row of page.items) {
      const seen = newest.get(row.id);
      if (seen === undefined || row.version > seen.version) newest.set(row.id, row);
    }
  }
  return pages.map((page) => {
    const items = page.items.filter((row) => newest.get(row.id) === row);
    return items.length === page.items.length ? page : { ...page, items };
  });
}

export const channelStatusQuery = (api: ApiClient, id: string) =>
  queryOptions({
    queryKey: monitoringKeys.channelStatus(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/api/v1/channels/{id}/status", { params: { path: { id } }, signal })),
    structuralSharing: (shown: unknown, fresh: unknown) =>
      mergeChannelStatus(shown as ChannelStatus | undefined, fresh as ChannelStatus),
    refetchInterval: DETAIL_REFRESH_MS,
    ...STATUS_READ,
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
    ...STATUS_READ,
  });

/** Pages of history an operator reads a screen at a time. */
export const HISTORY_PAGE_SIZE = 20;
/**
 * History is read again on this beat. Live changes go to the top of the status changes' first
 * page, which is kept to a page's size; the read puts back what that trimmed and anything the
 * paging moved, so a page left open for days stays both bounded and right. The request logs
 * have no events at all: without the beat, "the last hour" would be the hour before the page
 * was opened.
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
    ...STATUS_READ,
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
    refetchInterval: HISTORY_REFRESH_MS,
    ...STATUS_READ,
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
    refetchInterval: HISTORY_REFRESH_MS,
    ...STATUS_READ,
  });
