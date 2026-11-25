/**
 * Status strips: one cell per minute (or per round, or hour), oldest first, as the API gives
 * them. Pure helpers, so what a strip says to a screen reader is tested without rendering.
 */

import type { Status } from "@/api/client";
import { STATUS_RANK } from "@/api/live-cache";

export type StripCell = Status | null;

/** A channel's strip: the worst status of its endpoints in each minute. */
export function worstStrip(strips: readonly (readonly StripCell[])[]): StripCell[] {
  const length = Math.max(0, ...strips.map((s) => s.length));
  return Array.from({ length }, (_, index) => {
    let worst: StripCell = null;
    for (const strip of strips) {
      const cell = strip[index] ?? null;
      if (cell !== null && (worst === null || STATUS_RANK[cell] > STATUS_RANK[worst])) worst = cell;
    }
    return worst;
  });
}

export interface StripRun {
  status: StripCell;
  length: number;
}

/** Consecutive cells of the same status. */
export function stripRuns(cells: readonly StripCell[]): StripRun[] {
  const runs: StripRun[] = [];
  for (const cell of cells) {
    const last = runs.at(-1);
    if (last !== undefined && last.status === cell) last.length += 1;
    else runs.push({ status: cell, length: 1 });
  }
  return runs;
}

/** The first cell that is still counting, as an index into the strip. */
export function provisionalIndex(start: string, provisionalFrom: string, cellMs = 60_000): number {
  const index = Math.round((Date.parse(provisionalFrom) - Date.parse(start)) / cellMs);
  return Number.isFinite(index) ? Math.max(0, index) : Number.POSITIVE_INFINITY;
}

/** What a strip shows, in words: runs of a status, oldest first, and what is still open. */
export function stripSummary(cells: readonly StripCell[], provisionalFrom: number): string {
  if (cells.length === 0) return "No history yet.";
  const runs = stripRuns(cells)
    .map((run) => `${run.status ?? "no data"} for ${run.length} min`)
    .join(", ");
  const open = cells.length - Math.min(provisionalFrom, cells.length);
  return `Last ${cells.length} minutes, oldest first: ${runs}.${
    open > 0 ? ` The last ${open} min are still counting.` : ""
  }`;
}
