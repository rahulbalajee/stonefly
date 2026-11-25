import { formatShortTime, formatTime } from "@/lib/format";
import { type StripCell, stripSummary } from "@/lib/strip";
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
 * A row of cells, one per minute, oldest first. Screen readers get the strip as one image
 * with its runs in words, not sixty cells read one by one; each cell's title says its minute
 * for a pointer. Inside a region that is not live (`<NotLive>`) it is dimmed, with the moment
 * it is known as of written across it.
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
  const strip = (
    <div
      role="img"
      aria-label={asOf === undefined ? summary : `As of ${formatTime(asOf)}: ${summary}`}
      className={cn(
        "flex h-5 min-w-40 items-stretch gap-px",
        asOf !== undefined && "opacity-40 grayscale",
        className,
      )}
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
            className={cn(
              "min-w-0.5 flex-1 rounded-[1px]",
              cell === null ? "bg-line" : STATUS_FILL[cell],
              open && "strip-provisional",
            )}
          />
        );
      })}
    </div>
  );
  if (asOf === undefined) return strip;
  return (
    <div data-not-live="" className="relative">
      {strip}
      {/* Said by the strip's own label; this is for the eye. */}
      <span aria-hidden="true" className="absolute inset-0 flex items-center justify-center">
        <span className="rounded-sm bg-surface/90 px-1.5 text-xs font-medium whitespace-nowrap">
          as of {formatTime(asOf)}
        </span>
      </span>
    </div>
  );
}

/** The key to every strip on a page, said once. */
export function StripLegend({ className }: { className?: string }) {
  return (
    <p className={cn("flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted", className)}>
      <span>One cell per minute, oldest first.</span>
      <span className="flex items-center gap-1.5">
        <span
          aria-hidden="true"
          className="inline-block h-3 w-2 rounded-[1px] bg-status-up strip-provisional"
        />
        Striped: still counting
      </span>
      <span className="flex items-center gap-1.5">
        <span aria-hidden="true" className="inline-block h-3 w-2 rounded-[1px] bg-line" />
        No data
      </span>
    </p>
  );
}
