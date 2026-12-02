import { CircleAlert, RefreshCw } from "lucide-react";
import type { ReactNode } from "react";
import { type LiveSnapshot, useLiveStatus } from "@/api/events";
import { formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";

/**
 * How live the page is, for the app header: a word and a dot, never colour alone. Not a live
 * region: the banner on the page announces what matters, once.
 *
 * "Live" only while nothing is known to be missing: a pending resync means changes were lost
 * and are being reloaded, so it reads "Reloading", and "Not live" once that is overdue. Both
 * warnings are outlined and bold, so they read across a room.
 */
export function LiveIndicator({ live }: { live: LiveSnapshot }) {
  if (live.connection === "idle") return null;
  const [word, tone, warn]: [string, string, boolean] =
    live.stale || (live.resyncPending && live.resyncOverdue)
      ? ["Not live", "bg-status-degraded", true]
      : live.resyncPending
        ? ["Reloading", "bg-status-degraded", true]
        : live.connection === "open"
          ? ["Live", "bg-status-up", false]
          : live.connection === "connecting"
            ? ["Connecting", "bg-status-unknown", false]
            : ["Reconnecting", "bg-status-unknown", false];
  return (
    <p
      className={cn(
        "inline-flex items-center gap-2 rounded-full border bg-surface px-3 py-1 text-sm font-medium whitespace-nowrap",
        warn ? "border-status-degraded bg-tint-degraded font-semibold" : "border-line-strong/45",
      )}
      {...(live.liveAsOf === undefined ? {} : { title: `Live as of ${formatTime(live.liveAsOf)}` })}
    >
      <span aria-hidden="true" className={cn("size-2 rounded-full", tone)} />
      {word}
    </p>
  );
}

/**
 * The live state in the sticky app header, on every page that follows the stream: a wall
 * scrolled down to its lower rows, or zoomed in, still shows it.
 */
export function HeaderLiveIndicator() {
  const live = useLiveStatus();
  return live.following ? <LiveIndicator live={live} /> : null;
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
    <div className="flex items-start gap-3 rounded-lg border border-line border-l-4 border-l-status-degraded bg-tint-degraded p-4 shadow-card">
      <CircleAlert className="mt-0.5 size-5 shrink-0 text-status-degraded" aria-hidden="true" />
      <div className="flex flex-col gap-1">
        <p className="font-semibold">{title}</p>
        <p className="text-sm text-muted">{children}</p>
      </div>
    </div>
  );
}
