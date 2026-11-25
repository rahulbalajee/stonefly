import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { json } from "@/test/render";
import { createApiClient, type ProbeTest } from "./client";
import { giveUpAt, PROBE_TEST_POLL_MS, probeTestQuery } from "./probe-tests";

/** A test no agent ever finishes, created on a server clock far from this machine's. */
function running(): ProbeTest {
  return {
    id: "t1",
    status: "running",
    source: { kind: "static", url: "https://origin.example.com/live/master.m3u8" },
    auth_profile_id: null,
    created_at: "2030-06-01T12:00:00Z",
    expires_at: "2030-06-01T12:00:30Z",
  } as ProbeTest;
}

describe("a probe test's polling", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("gives up at the test's own lifetime and a grace, counted on the server's clock", () => {
    // 30 s of lifetime from the server's two stamps, whatever this machine's clock says.
    expect(giveUpAt(running(), 1_000)).toBe(1_000 + 30_000 + 15_000);
  });

  it("asks every second, and stops asking at the deadline when the server never answers", async () => {
    let reads = 0;
    const api = createApiClient({
      baseUrl: "http://stonefly.test",
      fetch: async () => {
        reads += 1;
        return json(running());
      },
    });
    const client = new QueryClient();
    const deadline = giveUpAt(running(), Date.now());
    const observer = new QueryObserver(client, probeTestQuery(api, "t1", deadline));
    const unsubscribe = observer.subscribe(() => {});
    try {
      await vi.advanceTimersByTimeAsync(10);
      expect(reads).toBe(1);
      await vi.advanceTimersByTimeAsync(5 * PROBE_TEST_POLL_MS);
      expect(reads).toBe(6);

      // Up to the deadline it keeps asking; past it, never again.
      await vi.advanceTimersByTimeAsync(deadline - Date.now() + PROBE_TEST_POLL_MS);
      const atDeadline = reads;
      expect(atDeadline).toBeGreaterThan(40);
      await vi.advanceTimersByTimeAsync(60 * PROBE_TEST_POLL_MS);
      expect(reads).toBe(atDeadline);
    } finally {
      unsubscribe();
      client.clear();
    }
  });

  it("stops asking once the test is finished", async () => {
    let reads = 0;
    const api = createApiClient({
      baseUrl: "http://stonefly.test",
      fetch: async () => {
        reads += 1;
        return json({ ...running(), status: reads < 3 ? "running" : "expired" });
      },
    });
    const client = new QueryClient();
    const observer = new QueryObserver(
      client,
      probeTestQuery(api, "t1", giveUpAt(running(), Date.now())),
    );
    const unsubscribe = observer.subscribe(() => {});
    try {
      await vi.advanceTimersByTimeAsync(10 * PROBE_TEST_POLL_MS);
      expect(reads).toBe(3);
    } finally {
      unsubscribe();
      client.clear();
    }
  });
});
