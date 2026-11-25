import { CircleAlert, RefreshCw } from "lucide-react";
import type { LiveSnapshot } from "@/api/events";
import { formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";

/**
 * How live the page is, for its header: a word and a dot, never colour alone. Not a live
 * region: the banner below announces what matters, once.
 */
export function LiveIndicator({ live }: { live: LiveSnapshot }) {
  if (live.connection === "idle") return null;
  const [word, tone] = live.stale
    ? ["Not live", "bg-status-degraded"]
    : live.connection === "open"
      ? ["Live", "bg-status-up"]
      : live.connection === "connecting"
        ? ["Connecting", "bg-status-unknown"]
        : ["Reconnecting", "bg-status-unknown"];
  return (
    <p
      className="flex items-center gap-2 rounded-full border border-line px-3 py-1 text-sm"
      {...(live.liveAsOf === undefined ? {} : { title: `Live as of ${formatTime(live.liveAsOf)}` })}
    >
      <span aria-hidden="true" className={cn("size-2 rounded-full", tone)} />
      {word}
    </p>
  );
}

/**
 * Says when what the page shows may be out of date, or is being reloaded. The region is always
 * there, so a screen reader hears it appear, once, and nothing while the stream is healthy.
 */
export function LiveBanner({ live }: { live: LiveSnapshot }) {
  const stale = live.connection !== "idle" && live.stale;
  const reloading = !stale && live.resyncPending;
  // Always in the accessibility tree (never display: none), so the warning is announced when
  // it appears; visually hidden while empty, so it takes no room.
  return (
    <div
      role="status"
      aria-label="Live updates"
      className={stale || reloading ? undefined : "sr-only"}
    >
      {stale && (
        <div className="flex items-start gap-3 rounded-lg border border-status-degraded/60 bg-status-degraded/10 p-4">
          <CircleAlert className="mt-0.5 size-5 shrink-0 text-status-degraded" aria-hidden="true" />
          <div className="flex flex-col gap-1">
            <p className="font-medium">Live updates have stopped</p>
            <p className="text-sm text-muted">
              {live.lastLiveAt === undefined
                ? "Statuses here are as last read and may be out of date. "
                : `Statuses here may be out of date: last confirmed live at ${formatTime(live.lastLiveAt)}. `}
              {live.connection === "open"
                ? "The server has not heard new changes for a while."
                : "Trying to reconnect."}
            </p>
          </div>
        </div>
      )}
      {reloading && (
        <p className="flex items-center gap-2 text-sm text-muted">
          <RefreshCw className="size-4" aria-hidden="true" />
          Some live updates were missed; reloading.
        </p>
      )}
    </div>
  );
}
