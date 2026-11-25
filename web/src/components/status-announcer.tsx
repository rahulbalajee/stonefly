import { useEffect, useState } from "react";
import { useLiveEventsClient } from "@/api/events";
import type { ChannelMove } from "@/api/live-cache";

/** Moves that arrive together are said together, so an incident is one announcement. */
export const ANNOUNCE_AFTER_MS = 1_500;
const NAMED_AT_MOST = 3;

export function describeMoves(moves: readonly ChannelMove[]): string {
  if (moves.length <= NAMED_AT_MOST) {
    return moves.map((m) => `${m.name} is now ${m.to}.`).join(" ");
  }
  const byStatus = new Map<string, number>();
  for (const move of moves) byStatus.set(move.to, (byStatus.get(move.to) ?? 0) + 1);
  const parts = [...byStatus].map(([status, count]) => `${count} ${status}`);
  return `${moves.length} streams changed status: ${parts.join(", ")}.`;
}

/**
 * Announces live status changes of the streams on the page, politely and in batches: a
 * screen reader hears a stream go down without the page reading itself out on every event.
 */
export function StatusAnnouncer() {
  const live = useLiveEventsClient();
  const [message, setMessage] = useState("");
  useEffect(() => {
    let pending: ChannelMove[] = [];
    let timer: ReturnType<typeof setTimeout> | undefined;
    const stop = live.onChannelMove((move) => {
      pending = [...pending.filter((m) => m.channelId !== move.channelId), move];
      timer ??= setTimeout(() => {
        setMessage(describeMoves(pending));
        pending = [];
        timer = undefined;
      }, ANNOUNCE_AFTER_MS);
    });
    return () => {
      stop();
      clearTimeout(timer);
    };
  }, [live]);
  return (
    <div role="status" aria-label="Status changes" className="sr-only">
      {message}
    </div>
  );
}
