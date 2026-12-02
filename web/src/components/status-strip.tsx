import type { Status } from "@/api/client";
import { formatShortTime, formatTime } from "@/lib/format";
import { CELL_HEIGHT, type StripCell, stripSummary } from "@/lib/strip";
import { cn } from "@/lib/utils";
import { useNotLiveAsOf } from "./not-live";
import { STATUS_FILL, STATUS_WORD } from "./status-badge";

interface StatusStripProps {
  cells: readonly StripCell[];
  /** The start of the first cell, RFC 3339. */
  start: string;
  /** Index of the first cell still counting; it and every later cell are drawn striped. */
  provisionalFrom: number;
  cellMs?: number;
  className?: string;
}

/**
 * A row of cells, one per minute, oldest first. Each status has its own height as well as its
 * colour (`CELL_HEIGHT`), so the strip reads without telling red from green. Screen readers
 * get the strip as one image with its runs in words, not sixty cells read one by one; each
 * cell's title says its minute for a pointer. Inside a region that is not live (`<NotLive>`)
 * every cell is drawn in the `stale` grey, its height still telling the statuses apart, and its
 * name says the moment it is known as of. Nothing is written over the cells: the status badge
 * beside it says "as of" in words, and a label across the middle hid the minutes it qualified.
 */
export function StatusStrip({
  cells,
  start,
  provisionalFrom,
  cellMs = 60_000,
  className,
}: StatusStripProps) {
  const startMs = Date.parse(start);
  const asOf = useNotLiveAsOf();
  const summary = stripSummary(cells, provisionalFrom);
  return (
    <div
      role="img"
      aria-label={asOf === undefined ? summary : `As of ${formatTime(asOf)}: ${summary}`}
      data-not-live={asOf === undefined ? undefined : ""}
      className={cn("flex h-5 min-w-40 items-end gap-px", className)}
    >
      {cells.map((cell, index) => {
        const open = index >= provisionalFrom;
        const word = cell === null ? "no data" : STATUS_WORD[cell].toLowerCase();
        return (
          <span
            // Cells are positions in time: the index is their identity.
            // biome-ignore lint/suspicious/noArrayIndexKey: a cell is its minute's position
            key={index}
            title={`${formatShortTime(startMs + index * cellMs)} ${word}${open ? ", still counting" : ""}`}
            data-status={cell ?? "none"}
            data-provisional={open ? "true" : undefined}
            style={{ height: `${CELL_HEIGHT[cell ?? "none"]}%` }}
            className={cn(
              "min-w-0.5 flex-1 rounded-[1px]",
              asOf !== undefined ? "bg-stale" : cell === null ? NO_DATA_FILL : STATUS_FILL[cell],
              open && "strip-provisional",
            )}
          />
        );
      })}
    </div>
  );
}

/** A minute without reads: a low mark in the muted colour, 3:1 like the statuses. */
export const NO_DATA_FILL = "bg-muted";

/** One cell drawn as a strip draws it, for a legend. */
function Swatch({ status, provisional = false }: { status: Status | null; provisional?: boolean }) {
  return (
    <span aria-hidden="true" className="inline-flex h-3 w-2 items-end">
      <span
        style={{ height: `${CELL_HEIGHT[status ?? "none"]}%` }}
        className={cn(
          "w-full rounded-[1px]",
          status === null ? NO_DATA_FILL : STATUS_FILL[status],
          provisional && "strip-provisional",
        )}
      />
    </span>
  );
}

/** The key to every strip on a page, said once: shapes and colours, in words. */
export function StripLegend({ className }: { className?: string }) {
  return (
    <p className={cn("flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted", className)}>
      <span>One cell per minute, oldest first. Taller is worse:</span>
      {(["up", "unknown", "degraded", "down"] as const).map((status) => (
        <span key={status} className="flex items-center gap-1.5">
          <Swatch status={status} />
          {STATUS_WORD[status]}
        </span>
      ))}
      <span className="flex items-center gap-1.5">
        <Swatch status={null} />
        No data
      </span>
      <span className="flex items-center gap-1.5">
        <Swatch status="down" provisional />
        Striped: still counting
      </span>
    </p>
  );
}
