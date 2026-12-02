import { QueryClient, queryOptions, useQuery } from "@tanstack/react-query";
import { type ApiClient, ApiError, unwrap } from "./client";
import { useApiClient } from "./context";

const MAX_TRANSIENT_RETRIES = 2;

/**
 * For reads on a beat that say what is happening now: statuses, history and the agents. By
 * default TanStack pauses a read while the browser says it is offline (`networkMode:
 * "online"`), without a word, so a page would keep showing its last read as if current. These
 * go out regardless: offline they fail, and the page says its view is the last read's
 * (`ReadFailed`) as for any failed read.
 */
export const STATUS_READ = { networkMode: "always" } as const;

/** Retries transient failures only. A 4xx means the request itself is wrong; repeating it won't help. */
export function createQueryClient(): QueryClient {
  return new QueryClient({
    defaultOptions: {
      queries: {
        retry: (failureCount, error) =>
          error instanceof ApiError
            ? error.isTransient && failureCount < MAX_TRANSIENT_RETRIES
            : failureCount < MAX_TRANSIENT_RETRIES,
        refetchOnWindowFocus: true,
      },
      mutations: { retry: false },
    },
  });
}

export const meQuery = (api: ApiClient) =>
  queryOptions({
    queryKey: ["me"] as const,
    queryFn: async ({ signal }) => unwrap(await api.GET("/api/v1/me", { signal })),
    staleTime: 5 * 60_000,
  });

export function useMe() {
  return useQuery(meQuery(useApiClient()));
}
