import { createContext, type ReactNode, use } from "react";
import type { LiveSnapshot } from "@/api/events";

/**
 * While the page is not live (stale, or reloading after a resync), the moment the statuses in
 * a region are known complete up to; undefined while live. Status badges and strips in the
 * region dim themselves and say "as of" that moment, so a wall display scrolled away from the
 * page's warning, or zoomed in, still shows it on every row, in words and not by colour.
 *
 * Only regions that show a current status are wrapped: history (timelines, changes, the
 * request log) is what happened, and does not go out of date.
 */
const NotLiveContext = createContext<number | undefined>(undefined);

export function NotLive({ asOf, children }: { asOf: number | undefined; children: ReactNode }) {
  return <NotLiveContext value={asOf}>{children}</NotLiveContext>;
}

export function useNotLiveAsOf(): number | undefined {
  return use(NotLiveContext);
}

/**
 * When a region's statuses are known complete up to, if the page is not live: the newer of
 * the stream's own `asOf` and the region's last successful read (`dataUpdatedAt`), since a
 * read is complete as of when it was made, stream or no stream. Undefined while live, and on
 * a page that does not follow the stream.
 */
export function shownAsOf(live: LiveSnapshot, readAt: number): number | undefined {
  if (live.connection === "idle") return undefined;
  if (!live.stale && !live.resyncPending) return undefined;
  return Math.max(live.asOf ?? 0, readAt);
}
