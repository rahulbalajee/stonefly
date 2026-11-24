/**
 * Deleting something the API guards with a version: the delete happens only while the version
 * sent is still current, otherwise the answer is 409 `version_conflict`.
 *
 * The first try sends the version of what the page shows. After a conflict the latest is read
 * before a second try is offered, and that try sends the version just read. Taking it from the
 * page instead goes wrong two ways: a page whose form keeps what it read once (the auth profile
 * page) resends the stale version on every try, and a page that waits for a background refetch
 * resends it when the operator confirms before that refetch lands.
 */

import { useMutation } from "@tanstack/react-query";
import { useState } from "react";
import { ApiError } from "./client";

export interface VersionedDeleteOptions<T extends { version: number }> {
  /** What the page shows: a first try sends its version. */
  shown: T;
  /**
   * Reads the latest from the server, bypassing the cache. Read through the page's own query
   * (`fetchQuery` with `staleTime: 0`): the page then shows what a second try deletes, and a
   * read that fails or finds it gone replaces the page, this dialog included, with its error or
   * not-found view, so a second try is never offered without a version read after the conflict.
   */
  readLatest: () => Promise<T>;
  remove: (version: number) => Promise<unknown>;
  onDeleted: () => Promise<void>;
  /** Every refused try, after the conflict handling has started. */
  onFailed?: (error: Error) => void;
}

export interface VersionedDelete<T> {
  /** What confirming deletes: the latest read after a conflict, else what the page shows. */
  target: T;
  confirm: () => void;
  /** Forgets the last failure, as the dialog closes. */
  reset: () => void;
  deleting: boolean;
  /** The latest is being read after a conflict: there is nothing to confirm yet. */
  reading: boolean;
  error: Error | null;
  /** The last try met someone else's change. */
  conflict: boolean;
}

export function useVersionedDelete<T extends { version: number }>({
  shown,
  readLatest,
  remove,
  onDeleted,
  onFailed,
}: VersionedDeleteOptions<T>): VersionedDelete<T> {
  // The latest read after a conflict, with what the page showed when that try was sent. Once
  // the page shows something else (its form saved, its query refetched), that is newer than
  // the read and wins, so a later delete does not go out at a version the page moved past.
  const [read, setRead] = useState<{ over: T; latest: T } | null>(null);
  const [reading, setReading] = useState(false);

  const mutation = useMutation({
    mutationFn: ({ version }: { version: number; over: T }) => remove(version),
    onSuccess: () => onDeleted(),
    onError: (error, { over }) => {
      if (error instanceof ApiError && error.isVersionConflict) {
        // Set before the failure is shown, so a retry is never offered on the stale version.
        setReading(true);
        void readLatest()
          .then((latest) => setRead({ over, latest }))
          // A failed read keeps the version as it was; the page shows the failure (see
          // `readLatest`), and a try that reaches the server anyway conflicts and reads again.
          .catch(() => undefined)
          .finally(() => setReading(false));
      }
      onFailed?.(error);
    },
  });

  const target = read !== null && read.over === shown ? read.latest : shown;
  return {
    target,
    confirm: () => mutation.mutate({ version: target.version, over: shown }),
    reset: () => mutation.reset(),
    deleting: mutation.isPending,
    reading,
    error: mutation.error,
    conflict: mutation.error instanceof ApiError && mutation.error.isVersionConflict,
  };
}
