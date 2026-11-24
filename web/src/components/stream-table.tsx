import { Link } from "@tanstack/react-router";
import type { ReactNode } from "react";
import type { Channel } from "@/api/client";
import { formatDateTime } from "@/lib/format";
import { LabelChips } from "./label-chips";

export interface StreamColumn {
  header: string;
  cell: (channel: Channel) => ReactNode;
  className?: string;
}

/**
 * The columns of the stream list. PR 1.6b adds status, reason, the 60-minute strip, live-edge
 * lag and speed ratio by passing more columns, joined to a row by the channel id.
 */
export const CONFIG_COLUMNS: readonly StreamColumn[] = [
  {
    header: "Name",
    cell: (channel) => (
      <Link
        to="/streams/$id"
        params={{ id: channel.id }}
        className="font-medium text-accent underline-offset-4 hover:underline"
      >
        {channel.name}
      </Link>
    ),
  },
  { header: "Labels", cell: (channel) => <LabelChips labels={channel.labels} /> },
  {
    header: "Last changed",
    className: "whitespace-nowrap text-muted",
    cell: (channel) => (
      <time dateTime={channel.updated_at}>{formatDateTime(channel.updated_at)}</time>
    ),
  },
];

/** One row per stream. Scrolls sideways on its own when the text is too large to fit. */
export function StreamTable({
  channels,
  columns = CONFIG_COLUMNS,
}: {
  channels: readonly Channel[];
  columns?: readonly StreamColumn[];
}) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-left text-sm">
        <caption className="sr-only">Streams</caption>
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
          {channels.map((channel) => (
            <tr key={channel.id} className="border-b border-line last:border-b-0">
              {columns.map((column) => (
                <td key={column.header} className={`px-5 py-3 align-top ${column.className ?? ""}`}>
                  {column.cell(channel)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
