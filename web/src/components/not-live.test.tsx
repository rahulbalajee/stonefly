import { describe, expect, it } from "vitest";
import type { LiveSnapshot } from "@/api/events";
import { shownAsOf } from "./not-live";

const LIVE: LiveSnapshot = {
  connection: "open",
  following: true,
  stale: false,
  lastLiveAt: 1_000,
  asOf: 1_000,
  liveAsOf: "2027-01-15T08:00:00Z",
  resyncPending: false,
  resyncOverdue: false,
  silent: false,
  lastClosedReason: undefined,
};

describe("when a region's statuses are known as of", () => {
  it("says nothing while the page is live, or does not follow the stream", () => {
    expect(shownAsOf(LIVE, 500)).toBeUndefined();
    expect(shownAsOf({ ...LIVE, connection: "idle", stale: true }, 500)).toBeUndefined();
  });

  it("takes the newer of the stream's last proof and the region's last read", () => {
    // Stale, but the 30 s read landed after the last proof: a read is complete when made.
    expect(shownAsOf({ ...LIVE, stale: true }, 4_000)).toBe(4_000);
    expect(shownAsOf({ ...LIVE, stale: true }, 500)).toBe(1_000);
  });

  it("is said while a resync reloads, not only once it is overdue", () => {
    expect(shownAsOf({ ...LIVE, resyncPending: true }, 500)).toBe(1_000);
  });
});
