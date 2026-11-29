import { RefreshCw } from "lucide-react";
import type { Ref } from "react";
import { Button } from "./ui/button";

/**
 * Said when a save comes back after the operator typed more: the save went through, and what
 * they typed while it was on its way is kept as unsaved changes, for the next save.
 */
export const EDITS_KEPT = "Saved. What you changed while it was saving is not saved yet.";

interface ConflictNoticeProps {
  /** Reloads the latest version and lays the operator's edits on top. */
  onKeepEdits: () => void;
  /** Reloads the latest version and drops the operator's edits. */
  onDiscardEdits: () => void;
  busy: boolean;
  ref?: Ref<HTMLDivElement>;
}

/**
 * Someone saved this item after it was opened, so the save was refused rather than silently
 * overwriting their change (optimistic concurrency, 409 `version_conflict`). Both ways out
 * reload the latest version; the operator chooses whether their edits come along.
 */
export function ConflictNotice({ onKeepEdits, onDiscardEdits, busy, ref }: ConflictNoticeProps) {
  return (
    <div
      ref={ref}
      role="alert"
      tabIndex={-1}
      aria-labelledby="conflict-title"
      className="flex flex-col gap-3 rounded-md border border-status-degraded/60 border-l-4 border-l-status-degraded bg-tint-degraded p-4"
    >
      <div className="flex flex-col gap-1">
        <p id="conflict-title" className="font-semibold">
          Someone else changed this while you were editing
        </p>
        <p className="text-sm text-muted">
          Nothing was overwritten. Load their version and keep your edits on top, or start again
          from their version.
        </p>
      </div>
      <div className="flex flex-wrap gap-2">
        <Button variant="primary" size="sm" disabled={busy} onClick={onKeepEdits}>
          <RefreshCw aria-hidden="true" />
          Load theirs, keep my edits
        </Button>
        <Button size="sm" disabled={busy} onClick={onDiscardEdits}>
          Load theirs, discard my edits
        </Button>
      </div>
    </div>
  );
}

/** Says what a merge after a conflict did, so the operator checks before saving again. */
export function MergedNotice({
  notes,
  ref,
}: {
  notes: readonly string[];
  ref?: Ref<HTMLDivElement>;
}) {
  return (
    <div
      ref={ref}
      role="status"
      tabIndex={-1}
      className="flex flex-col gap-1 rounded-md border border-line border-l-4 border-l-accent bg-surface-raised p-4 text-sm"
    >
      <p className="font-semibold">Loaded the latest version with your edits on top.</p>
      <p className="text-muted">Check the form, then save again.</p>
      {notes.length > 0 && (
        <ul className="list-disc pl-5">
          {notes.map((note) => (
            <li key={note}>{note}</li>
          ))}
        </ul>
      )}
    </div>
  );
}
