import { CircleAlert, RefreshCw } from "lucide-react";
import type { ReactNode } from "react";
import type { LiveSnapshot } from "@/api/events";
import { formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";

/**
 * How live the page is, for its header: a word and a dot, never colour alone. Not a live
 * region: the banner below announces what matters, once.
 *
 * "Live" only while nothing is known to be missing: a pending resync means changes were lost
 * and are being reloaded, so it reads "Reloading", and "Not live" once that is overdue.
 */
export function LiveIndicator({ live }: { live: LiveSnapshot }) {
  if (live.connection === "idle") return null;
  const [word, tone] =
    live.stale || (live.resyncPending && live.resyncOverdue)
      ? ["Not live", "bg-status-degraded"]
      : live.resyncPending
        ? ["Reloading", "bg-status-degraded"]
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
  const incomplete = !stale && live.resyncPending && live.resyncOverdue;
  const reloading = !stale && !incomplete && live.resyncPending;
  // Always in the accessibility tree (never display: none), so the warning is announced when
  // it appears; visually hidden while empty, so it takes no room.
  return (
    <div
      role="status"
      aria-label="Live updates"
      className={stale || incomplete || reloading ? undefined : "sr-only"}
    >
      {stale && (
        <Warning title="Live updates have stopped">
          {live.lastLiveAt === undefined
            ? "Statuses here are as last read and may be out of date. "
            : `Statuses here may be out of date: last confirmed live at ${formatTime(live.lastLiveAt)}. `}
          {live.connection !== "open"
            ? "Trying to reconnect."
            : live.silent
              ? "Nothing has arrived from the server for a while, not even a heartbeat, so the connection may be lost. Reconnecting."
              : "The server has not heard new changes for a while."}
        </Warning>
      )}
      {incomplete && (
        <Warning title="Live updates are incomplete">
          Some updates were missed and reloading has not worked yet, so statuses here may be out of
          date. Still trying.
        </Warning>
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

function Warning({ title, children }: { title: string; children: ReactNode }) {
  return (
    <div className="flex items-start gap-3 rounded-lg border border-status-degraded/60 bg-status-degraded/10 p-4">
      <CircleAlert className="mt-0.5 size-5 shrink-0 text-status-degraded" aria-hidden="true" />
      <div className="flex flex-col gap-1">
        <p className="font-medium">{title}</p>
        <p className="text-sm text-muted">{children}</p>
      </div>
    </div>
  );
}
