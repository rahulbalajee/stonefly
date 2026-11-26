import { useEffect, useRef, useState } from "react";
import type { Status } from "@/api/client";
import type { ChannelMove } from "@/api/live-cache";

/** Moves that arrive together are said together, so an incident is one announcement. */
export const ANNOUNCE_AFTER_MS = 1_500;
const NAMED_AT_MOST = 3;

/** A stream as a page shows it: enough to tell when its status moved. */
export interface ShownStatus {
  id: string;
  name: string;
  status: Status;
  /** The view's version: a newer view of the same stream has a higher one. */
  version: number;
  /** Since when it has had its status, RFC 3339; null before its first judgement. */
  since?: string | null;
}

/**
 * The streams that need attention as a page shows them, with what their read vouches for. The
 * read is capped, so a stream not in it may have been left out rather than up.
 */
export interface AttentionShown {
  streams: readonly ShownStatus[];
  /** The statuses the read held every stream of; at any other, the cap may have cut some. */
  complete: readonly Status[];
  /** When the read was taken, RFC 3339. */
  asOf: string | undefined;
}

interface AttentionBefore {
  ids: ReadonlySet<string>;
  complete: ReadonlySet<Status>;
  /** Milliseconds; NaN when unknown, which no time is after. */
  asOf: number;
}

function millis(at: string | null | undefined): number {
  return at === null || at === undefined ? Number.NaN : Date.parse(at);
}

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
 * The streams a page shows, each once, at its newest view: a stream can be in two lists (the
 * overview's attention section and its list), read at different moments. Undefined while no
 * list has loaded, so the first one loaded is taken as what the page starts from.
 */
export function shownStatuses(
  ...lists: (readonly ShownStatus[] | undefined)[]
): ShownStatus[] | undefined {
  if (lists.every((list) => list === undefined)) return undefined;
  const newest = new Map<string, ShownStatus>();
  for (const list of lists) {
    for (const stream of list ?? []) {
      const seen = newest.get(stream.id);
      if (seen === undefined || stream.version > seen.version) {
        newest.set(stream.id, {
          id: stream.id,
          name: stream.name,
          status: stream.status,
          version: stream.version,
        });
      }
    }
  }
  return [...newest.values()];
}

/**
 * Announces status changes of the streams on the page, politely and in batches: a screen
 * reader hears a stream go down without the page reading itself out on every event.
 *
 * It compares what the page shows with what it showed before, so a change is said however it
 * arrived: an event, the periodic read, or the reload after a resync that brings back changes
 * the events missed. What a page shows first, and a stream that merely appears (a filter, a
 * new page), are not changes. Except in `attention`, the streams that are not up: one that
 * comes into it after it first loaded has just stopped being up, even when no other list held
 * it (past the overview's first page). That list is capped, though, so a stream left out of
 * one read can come into the next without moving at all (another recovered and made room): it
 * is said only when the read before held every stream at its status, or when its status began
 * after that read.
 */
export function StatusAnnouncer({
  channels,
  attention,
}: {
  channels: readonly ShownStatus[] | undefined;
  attention?: AttentionShown | undefined;
}) {
  const known = useRef<Map<string, Status> | undefined>(undefined);
  const inAttention = useRef<AttentionBefore | undefined>(undefined);
  const pending = useRef(new Map<string, ChannelMove>());
  const timer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const [said, setSaid] = useState({ text: "", count: 0 });

  useEffect(() => {
    const move = (channel: ShownStatus, from: Status) =>
      pending.current.set(channel.id, {
        channelId: channel.id,
        name: channel.name,
        from,
        to: channel.status,
      });
    const shownBefore = known.current;
    if (channels !== undefined) {
      // Only what is shown now: a stream that left (another filter, out of the attention
      // section) and comes back is an appearance, judged against nothing stale.
      const now = new Map<string, Status>();
      for (const channel of channels) {
        const was = shownBefore?.get(channel.id);
        if (was !== undefined && was !== channel.status) move(channel, was);
        now.set(channel.id, channel.status);
      }
      known.current = now;
    }
    if (attention !== undefined) {
      const before = inAttention.current;
      for (const channel of attention.streams) {
        if (
          before === undefined ||
          before.ids.has(channel.id) ||
          // A stream another list showed is said by its own move, once.
          shownBefore?.has(channel.id) === true
        ) {
          continue;
        }
        // Not in it before. Where that read held every stream at this status, it was up then
        // (reads leave up streams out) or added since. Where the cap cut this status short,
        // it may have been left out, down for hours: only a status begun since is a change.
        if (before.complete.has(channel.status) || millis(channel.since) > before.asOf) {
          move(channel, "up");
        }
      }
      inAttention.current = {
        ids: new Set(attention.streams.map((channel) => channel.id)),
        complete: new Set(attention.complete),
        asOf: millis(attention.asOf),
      };
    }
    if (pending.current.size === 0 || timer.current !== undefined) return;
    timer.current = setTimeout(() => {
      timer.current = undefined;
      const moves = [...pending.current.values()];
      pending.current = new Map();
      setSaid((last) => ({ text: describeMoves(moves), count: last.count + 1 }));
    }, ANNOUNCE_AFTER_MS);
  }, [channels, attention]);

  useEffect(() => () => clearTimeout(timer.current), []);

  return (
    <div role="status" aria-label="Status changes" className="sr-only">
      {/* A new node for each announcement: the same words said twice in a row (another four
          streams down) would otherwise change nothing, and be heard once. */}
      <span key={said.count}>{said.text}</span>
    </div>
  );
}
