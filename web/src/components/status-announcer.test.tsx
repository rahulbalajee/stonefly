import { act, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Status } from "@/api/client";
import { listen } from "@/test/announcements";
import {
  ANNOUNCE_AFTER_MS,
  type AttentionShown,
  type ShownStatus,
  StatusAnnouncer,
  shownStatuses,
} from "./status-announcer";

function stream(id: string, status: Status, version: number, since?: string): ShownStatus {
  return { id, name: `Example ${id}`, status, version, ...(since === undefined ? {} : { since }) };
}

/** An attention read that held every stream it could, read at `asOf`. */
function attention(
  streams: ShownStatus[],
  complete: Status[] = ["down", "degraded", "unknown"],
  asOf = "2027-01-15T09:00:00Z",
): AttentionShown {
  return { streams, complete, asOf };
}

/** Lets the batch window pass and the observer's records arrive. */
async function afterBatch() {
  await act(async () => {
    vi.advanceTimersByTime(ANNOUNCE_AFTER_MS);
  });
  await act(async () => {
    await Promise.resolve();
  });
}

describe("the status announcer", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("says nothing of what a page shows first, nor of a stream that only appears", async () => {
    const { rerender } = render(<StatusAnnouncer channels={undefined} />);
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    rerender(<StatusAnnouncer channels={[stream("a", "down", 1)]} />);
    rerender(<StatusAnnouncer channels={[stream("a", "down", 1), stream("b", "up", 1)]} />);
    await afterBatch();
    expect(heard).toEqual([]);
  });

  it("says the moves of one batch once, whatever shows them: an event or a read", async () => {
    const { rerender } = render(
      <StatusAnnouncer channels={[stream("a", "up", 1), stream("b", "up", 1)]} />,
    );
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    rerender(<StatusAnnouncer channels={[stream("a", "down", 2), stream("b", "up", 1)]} />);
    rerender(<StatusAnnouncer channels={[stream("a", "down", 2), stream("b", "degraded", 2)]} />);
    // The same data again, as a read that found nothing new: no second announcement.
    rerender(<StatusAnnouncer channels={[stream("a", "down", 2), stream("b", "degraded", 2)]} />);
    await afterBatch();
    expect(heard).toEqual(["Example a is now down. Example b is now degraded."]);
    rerender(<StatusAnnouncer channels={[stream("a", "down", 2), stream("b", "degraded", 2)]} />);
    await afterBatch();
    expect(heard).toHaveLength(1);
  });

  it("says the same words again when the same thing happens again", async () => {
    const four = (status: Status, version: number, from = 0) =>
      [0, 1, 2, 3].map((i) => stream(String(from + i), status, version));
    const { rerender } = render(
      <StatusAnnouncer channels={[...four("up", 1), ...four("up", 1, 4)]} />,
    );
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    rerender(<StatusAnnouncer channels={[...four("down", 2), ...four("up", 1, 4)]} />);
    await afterBatch();
    rerender(<StatusAnnouncer channels={[...four("down", 2), ...four("down", 2, 4)]} />);
    await afterBatch();
    expect(heard).toEqual([
      "4 streams changed status: 4 down.",
      "4 streams changed status: 4 down.",
    ]);
  });

  it("says a stream that comes into the attention list, but not what that list held first", async () => {
    const { rerender } = render(
      <StatusAnnouncer channels={[stream("a", "up", 1)]} attention={undefined} />,
    );
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    // The attention list loads after the other: what it holds then is no change.
    rerender(
      <StatusAnnouncer
        channels={[stream("a", "up", 1), stream("b", "down", 3)]}
        attention={attention([stream("b", "down", 3)])}
      />,
    );
    await afterBatch();
    expect(heard).toEqual([]);
    rerender(
      <StatusAnnouncer
        channels={[stream("a", "up", 1), stream("b", "down", 3), stream("c", "degraded", 2)]}
        attention={attention([stream("b", "down", 3), stream("c", "degraded", 2)])}
      />,
    );
    await afterBatch();
    expect(heard).toEqual(["Example c is now degraded."]);

    // b recovers and leaves (no other list holds it); when it goes down again, that is said.
    rerender(
      <StatusAnnouncer
        channels={[stream("a", "up", 1), stream("c", "degraded", 2)]}
        attention={attention([stream("c", "degraded", 2)])}
      />,
    );
    rerender(
      <StatusAnnouncer
        channels={[stream("a", "up", 1), stream("b", "down", 5), stream("c", "degraded", 2)]}
        attention={attention([stream("b", "down", 5), stream("c", "degraded", 2)])}
      />,
    );
    await afterBatch();
    expect(heard).toEqual(["Example c is now degraded.", "Example b is now down."]);
  });

  it("says nothing of a long-down stream that a capped attention list rotates in", async () => {
    const LONG_AGO = "2027-01-15T06:00:00Z";
    // The read stopped at the cap among the down streams: z was left out, not up.
    const { rerender } = render(
      <StatusAnnouncer
        channels={[stream("a", "down", 2, LONG_AGO)]}
        attention={attention(
          [stream("a", "down", 2, LONG_AGO), stream("b", "down", 2, LONG_AGO)],
          ["degraded", "unknown"],
        )}
      />,
    );
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    // a recovers; the next read has room for z, down since long before the read before.
    rerender(
      <StatusAnnouncer
        channels={[stream("a", "up", 3, "2027-01-15T09:00:10Z"), stream("b", "down", 2)]}
        attention={attention(
          [stream("b", "down", 2, LONG_AGO), stream("z", "down", 2, LONG_AGO)],
          ["down", "degraded", "unknown"],
          "2027-01-15T09:00:30Z",
        )}
      />,
    );
    await afterBatch();
    expect(heard).toEqual(["Example a is now up."]);
  });

  it("says a stream that comes into a capped attention list after a change", async () => {
    // Capped among the down streams, read at 09:00.
    const { rerender } = render(
      <StatusAnnouncer
        channels={[]}
        attention={attention([stream("a", "down", 2)], ["degraded", "unknown"])}
      />,
    );
    const heard = listen(screen.getByRole("status", { name: "Status changes" }));
    rerender(
      <StatusAnnouncer
        channels={[]}
        attention={attention(
          [
            // Down since after that read: a change, though the cap cut down streams short.
            stream("x", "down", 2, "2027-01-15T09:00:05Z"),
            stream("a", "down", 2),
            // Degraded streams were all read then, and y was not one: a change too.
            stream("y", "degraded", 2, "2027-01-15T08:00:00Z"),
          ],
          ["degraded", "unknown"],
          "2027-01-15T09:00:30Z",
        )}
      />,
    );
    await afterBatch();
    expect(heard).toEqual(["Example x is now down. Example y is now degraded."]);
  });

  it("takes each stream's newest view when two lists show it", () => {
    expect(
      shownStatuses(
        [stream("a", "up", 1), stream("b", "down", 4)],
        [stream("a", "down", 2), stream("b", "up", 3)],
        undefined,
      ),
    ).toEqual([stream("a", "down", 2), stream("b", "down", 4)]);
    expect(shownStatuses(undefined, undefined)).toBeUndefined();
  });
});
