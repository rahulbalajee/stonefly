/**
 * Queries for the monitoring configuration: streams (channels and their endpoints), auth
 * profiles and probe profiles.
 *
 * Every cache key is built here, so code that changes the data (a save, and later the live
 * event stream of PR 1.6b) invalidates or updates exactly the entries that hold it.
 */

import { infiniteQueryOptions, type QueryKey, queryOptions, useQuery } from "@tanstack/react-query";
import type { ApiClient, AuthProfile, Endpoint, Permission, ProbeProfile } from "./client";
import { unwrap } from "./client";
import { useApiClient } from "./context";
import { STATUS_READ, useMe } from "./queries";

/** Page size of the lists an operator scrolls. */
export const LIST_PAGE_SIZE = 50;
/** Page size when every item is needed (a select, a stream's endpoints): the API's maximum. */
const FULL_PAGE_SIZE = 200;
/** A stream rarely has more than a handful of endpoints; this only bounds a runaway loop. */
const MAX_PAGES = 50;

export const monitoringKeys = {
  channels: ["channels"] as const,
  channelList: (labels: string) => ["channels", "list", { labels }] as const,
  channel: (id: string) => ["channels", "detail", id] as const,
  endpoints: ["endpoints"] as const,
  channelEndpoints: (channelId: string) => ["endpoints", "by-channel", channelId] as const,
  profileEndpoints: (authProfileId: string) =>
    ["endpoints", "by-auth-profile", authProfileId] as const,
  authProfiles: ["auth-profiles"] as const,
  authProfileList: ["auth-profiles", "list"] as const,
  authProfileAll: ["auth-profiles", "all"] as const,
  authProfile: (id: string) => ["auth-profiles", "detail", id] as const,
  probeProfiles: ["probe-profiles"] as const,
  probeProfileAll: ["probe-profiles", "all"] as const,

  /**
   * Status reads. Everything under `status` is what the live event stream keeps current, and
   * what a `resync` reloads.
   */
  status: ["status"] as const,
  statusOverviews: ["status", "overview"] as const,
  /** `statuses` is the status filter as the API takes it, comma-separated. */
  statusOverview: (labels: string, statuses: string) =>
    ["status", "overview", { labels, statuses }] as const,
  /** Every stream that needs attention, all its pages: its own entry, kept like any overview. */
  attentionOverview: (labels: string) =>
    ["status", "overview", { labels, statuses: "down,degraded,unknown", attention: true }] as const,
  channelStatus: (channelId: string) => ["status", "channel", channelId] as const,
  statusChanges: (endpointId: string) => ["status", "changes", endpointId] as const,
  endpointHistory: (endpointId: string) => ["status", "history", endpointId] as const,
  timeline: (endpointId: string, resolution: string) =>
    ["status", "history", endpointId, "timeline", resolution] as const,
  polls: (endpointId: string) => ["status", "history", endpointId, "polls"] as const,
  samples: (endpointId: string) => ["status", "history", endpointId, "samples"] as const,

  agents: ["agents"] as const,
  agentList: (live: string) => ["agents", "list", { live }] as const,
  probeTest: (id: string) => ["probe-tests", id] as const,
};

/**
 * The statuses an overview's key filters on (`statusOverview`, `attentionOverview`), or
 * undefined when it shows every status: a row that moves to another status leaves it.
 */
export function statusFilterOf(key: QueryKey): string[] | undefined {
  const params = key[2];
  if (typeof params !== "object" || params === null || !("statuses" in params)) return undefined;
  const { statuses } = params;
  return typeof statuses === "string" && statuses !== "" ? statuses.split(",") : undefined;
}

/** Follows `next_cursor` until the last page. */
async function allPages<T>(
  fetchPage: (cursor: string | undefined) => Promise<{ items: T[]; next_cursor?: string | null }>,
): Promise<T[]> {
  const items: T[] = [];
  let cursor: string | undefined;
  for (let page = 0; page < MAX_PAGES; page += 1) {
    const result = await fetchPage(cursor);
    items.push(...result.items);
    if (result.next_cursor === null || result.next_cursor === undefined) {
      return items;
    }
    cursor = result.next_cursor;
  }
  throw new Error(`Stopped after ${MAX_PAGES} pages; the list is larger than expected.`);
}

export const channelListQuery = (api: ApiClient, labels: string) =>
  infiniteQueryOptions({
    queryKey: monitoringKeys.channelList(labels),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/channels", {
          params: {
            query: {
              limit: LIST_PAGE_SIZE,
              ...(labels === "" ? {} : { labels }),
              ...(pageParam === undefined ? {} : { cursor: pageParam }),
            },
          },
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
  });

export const channelQuery = (api: ApiClient, id: string) =>
  queryOptions({
    queryKey: monitoringKeys.channel(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/api/v1/channels/{id}", { params: { path: { id } }, signal })),
  });

export function fetchChannelEndpoints(
  api: ApiClient,
  channelId: string,
  signal?: AbortSignal,
): Promise<Endpoint[]> {
  return allPages(async (cursor) =>
    unwrap(
      await api.GET("/api/v1/endpoints", {
        params: {
          query: {
            channel_id: channelId,
            limit: FULL_PAGE_SIZE,
            ...(cursor === undefined ? {} : { cursor }),
          },
        },
        ...(signal === undefined ? {} : { signal }),
      }),
    ),
  );
}

export const channelEndpointsQuery = (api: ApiClient, channelId: string) =>
  queryOptions({
    queryKey: monitoringKeys.channelEndpoints(channelId),
    queryFn: ({ signal }) => fetchChannelEndpoints(api, channelId, signal),
  });

/** The endpoints that use an auth profile: the ones to change before it can be deleted. */
export const profileEndpointsQuery = (api: ApiClient, authProfileId: string) =>
  queryOptions({
    queryKey: monitoringKeys.profileEndpoints(authProfileId),
    queryFn: async ({ signal }) =>
      unwrap(
        await api.GET("/api/v1/endpoints", {
          params: { query: { auth_profile_id: authProfileId, limit: LIST_PAGE_SIZE } },
          signal,
        }),
      ),
  });

export const authProfileListQuery = (api: ApiClient) =>
  infiniteQueryOptions({
    queryKey: monitoringKeys.authProfileList,
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/auth-profiles", {
          params: {
            query: {
              limit: LIST_PAGE_SIZE,
              ...(pageParam === undefined ? {} : { cursor: pageParam }),
            },
          },
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
  });

/** Every auth profile, for choosing one on an endpoint and naming it in tables. */
export const authProfilesAllQuery = (api: ApiClient) =>
  queryOptions({
    queryKey: monitoringKeys.authProfileAll,
    queryFn: ({ signal }): Promise<AuthProfile[]> =>
      allPages(async (cursor) =>
        unwrap(
          await api.GET("/api/v1/auth-profiles", {
            params: {
              query: { limit: FULL_PAGE_SIZE, ...(cursor === undefined ? {} : { cursor }) },
            },
            signal,
          }),
        ),
      ),
  });

export const authProfileQuery = (api: ApiClient, id: string) =>
  queryOptions({
    queryKey: monitoringKeys.authProfile(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/api/v1/auth-profiles/{id}", { params: { path: { id } }, signal })),
  });

/**
 * Every probe profile, for choosing one on an endpoint and naming it in tables: the built-ins,
 * then the tenant's own. Tenants write their own, so it is read as fresh as the auth profiles.
 */
export const probeProfilesQuery = (api: ApiClient) =>
  queryOptions({
    queryKey: monitoringKeys.probeProfileAll,
    queryFn: ({ signal }): Promise<ProbeProfile[]> =>
      allPages(async (cursor) =>
        unwrap(
          await api.GET("/api/v1/probe-profiles", {
            params: {
              query: { limit: FULL_PAGE_SIZE, ...(cursor === undefined ? {} : { cursor }) },
            },
            signal,
          }),
        ),
      ),
  });

export function useProbeProfiles() {
  return useQuery(probeProfilesQuery(useApiClient()));
}

/** `live`: "true" only agents seen within the liveness timeout, "false" only the others, "" all. */
export const agentListQuery = (api: ApiClient, live: "" | "true" | "false") =>
  infiniteQueryOptions({
    queryKey: monitoringKeys.agentList(live),
    queryFn: async ({ pageParam, signal }) =>
      unwrap(
        await api.GET("/api/v1/agents", {
          params: {
            query: {
              limit: LIST_PAGE_SIZE,
              ...(live === "" ? {} : { live: live === "true" }),
              ...(pageParam === undefined ? {} : { cursor: pageParam }),
            },
          },
          signal,
        }),
      ),
    initialPageParam: undefined as string | undefined,
    getNextPageParam: (page) => page.next_cursor ?? undefined,
    // Liveness and last-seen move with every agent poll.
    refetchInterval: 15_000,
    ...STATUS_READ,
  });

export function useAuthProfilesAll(enabled = true) {
  return useQuery({ ...authProfilesAllQuery(useApiClient()), enabled });
}

/**
 * Whether the signed-in user holds `permission`. False until the user is known, so a control
 * appears once instead of flashing. The API enforces permissions regardless; this only hides
 * what would be refused.
 */
export function useCan(permission: Permission): boolean {
  const me = useMe();
  return me.data?.permissions.includes(permission) ?? false;
}
