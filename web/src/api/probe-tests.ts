/**
 * Probe tests: an agent reads a URL once, before it is saved, and says what it found (D2 of
 * the Phase 1 plan). The console starts one and reads it again every second until it is
 * `completed` or `expired`.
 */

import { queryOptions } from "@tanstack/react-query";
import type { ApiClient, ProbeTest } from "./client";
import { unwrap } from "./client";
import { monitoringKeys } from "./monitoring";

export const PROBE_TEST_POLL_MS = 1_000;
/** Past the test's own expiry, how long to wait for the server to say so before giving up. */
const EXPIRY_GRACE_MS = 15_000;

export function isFinished(test: ProbeTest | undefined): boolean {
  return test?.status === "completed" || test?.status === "expired";
}

/**
 * When the console stops asking: the test's own lifetime (expires_at minus created_at, both
 * on the server's clock, so a skewed clock here does not matter) from when it was started,
 * plus a grace.
 */
export function giveUpAt(test: ProbeTest, startedAt: number): number {
  const lifetime = Date.parse(test.expires_at) - Date.parse(test.created_at);
  return startedAt + (Number.isFinite(lifetime) ? lifetime : 30_000) + EXPIRY_GRACE_MS;
}

export const probeTestQuery = (api: ApiClient, id: string, deadline: number) =>
  queryOptions({
    queryKey: monitoringKeys.probeTest(id),
    queryFn: async ({ signal }) =>
      unwrap(await api.GET("/api/v1/probe-tests/{id}", { params: { path: { id } }, signal })),
    refetchInterval: (query) =>
      isFinished(query.state.data) || Date.now() > deadline ? false : PROBE_TEST_POLL_MS,
    // A test's result never changes once it is in; there is nothing to refresh.
    staleTime: Number.POSITIVE_INFINITY,
    refetchOnWindowFocus: false,
  });

export async function startProbeTest(
  api: ApiClient,
  url: string,
  authProfileId: string,
): Promise<ProbeTest> {
  return unwrap(
    await api.POST("/api/v1/probe-tests", {
      body: {
        source: { kind: "static", url: url.trim() },
        auth_profile_id: authProfileId === "" ? null : authProfileId,
      },
    }),
  );
}
