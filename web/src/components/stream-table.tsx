import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

export interface StreamColumn<Row> {
  header: string;
  cell: (row: Row) => ReactNode;
  className?: string;
}

/**
 * One row per stream, with the columns the page passes. Scrolls sideways on its own when the
 * text is too large to fit.
 */
export function StreamTable<Row extends { id: string }>({
  rows,
  columns,
  caption = "Streams",
}: {
  rows: readonly Row[];
  columns: readonly StreamColumn<Row>[];
  caption?: string;
}) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-left text-sm">
        <caption className="sr-only">{caption}</caption>
        <thead>
          <tr className="border-b border-line text-xs text-muted">
            {columns.map((column) => (
              <th key={column.header} scope="col" className="px-5 py-2.5 font-medium">
                {column.header}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.id} className="border-b border-line last:border-b-0">
              {columns.map((column) => (
                <td key={column.header} className={cn("px-5 py-3 align-top", column.className)}>
                  {column.cell(row)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
