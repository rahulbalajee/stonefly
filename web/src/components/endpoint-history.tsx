import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";
import type {
  Poll,
  RenditionRead,
  RequestRecord,
  Sample,
  StatusChange,
  Timeline,
  TimelineCell,
  TimelineResolution,
} from "@/api/client";
import { useApiClient } from "@/api/context";
import {
  pollsQuery,
  RESOLUTIONS,
  samplesQuery,
  statusChangesQuery,
  timelineQuery,
} from "@/api/status";
import { formatBytes, formatDateTime, formatMs, formatRatio, formatTime } from "@/lib/format";
import { CELL_HEIGHT } from "@/lib/strip";
import { cn } from "@/lib/utils";
import { CopyFullUrl } from "./copy-full-url";
import { ErrorPanel } from "./error-panel";
import { NoData } from "./no-data";
import { ReadFailed } from "./read-failed";
import { STATUS_FILL, STATUS_WORD, StatusBadge } from "./status-badge";
import { NO_DATA_FILL } from "./status-strip";
import { Button } from "./ui/button";
import { Card, CardDescription, CardHeader, CardTitle } from "./ui/card";
import { Field } from "./ui/field";
import { Select } from "./ui/input";
import { Skeleton } from "./ui/skeleton";
import { Table, TableCaption, TableHead, TableHeader, TableRow } from "./ui/table";

export type RequestLogKind = "polls" | "samples";

interface EndpointHistoryProps {
  endpoints: readonly { id: string; name: string }[];
  endpointId: string;
  resolution: TimelineResolution;
  log: RequestLogKind;
  onChange: (next: {
    endpoint?: string;
    resolution?: TimelineResolution;
    log?: RequestLogKind;
  }) => void;
}

/**
 * One endpoint's history: its timeline at the chosen resolution, its status changes, and the
 * request log of its reload rounds and segment downloads. What is shown lives in the address.
 */
export function EndpointHistory({
  endpoints,
  endpointId,
  resolution,
  log,
  onChange,
}: EndpointHistoryProps) {
  const name = endpoints.find((e) => e.id === endpointId)?.name ?? "";
  return (
    <Card aria-labelledby="history-heading">
      <CardHeader>
        <div className="flex flex-wrap items-end justify-between gap-3">
          <div>
            <CardTitle id="history-heading">History</CardTitle>
            <CardDescription>What the agent saw, round by round.</CardDescription>
          </div>
          {endpoints.length > 1 && (
            <Field path="history-endpoint" label="Endpoint" className="min-w-48">
              {(control) => (
                <Select
                  {...control}
                  value={endpointId}
                  onChange={(event) => onChange({ endpoint: event.target.value })}
                >
                  {endpoints.map((e) => (
                    <option key={e.id} value={e.id}>
                      {e.name}
                    </option>
                  ))}
                </Select>
              )}
            </Field>
          )}
        </div>
      </CardHeader>
      <div className="flex flex-col divide-y divide-line px-5 [&>*]:py-5">
        <TimelineSection
          endpointId={endpointId}
          name={name}
          resolution={resolution}
          onResolution={(next) => onChange({ resolution: next })}
        />
        <StatusChanges endpointId={endpointId} name={name} />
        <RequestLog
          endpointId={endpointId}
          name={name}
          log={log}
          onLog={(next) => onChange({ log: next })}
        />
      </div>
    </Card>
  );
}

/** Two or three buttons, one pressed: a choice of view. */
function Toggle<T extends string>({
  label,
  options,
  value,
  onChange,
}: {
  label: string;
  options: readonly { value: T; label: ReactNode }[];
  value: T;
  onChange: (value: T) => void;
}) {
  return (
    <fieldset className="inline-flex min-w-0 flex-wrap gap-0.5 rounded-md border border-line-strong/45 bg-surface p-0.5 shadow-xs">
      <legend className="sr-only">{label}</legend>
      {options.map((option) => (
        <Button
          key={option.value}
          size="sm"
          variant={option.value === value ? "primary" : "ghost"}
          className="h-7 rounded-sm px-2.5 shadow-none"
          aria-pressed={option.value === value}
          onClick={() => onChange(option.value)}
        >
          {option.label}
        </Button>
      ))}
    </fieldset>
  );
}

function cellTitle(cell: TimelineCell, resolution: TimelineResolution): string {
  const word =
    cell.status === null || cell.status === undefined ? "downloads only" : STATUS_WORD[cell.status];
  const when = resolution === "hour" ? formatDateTime(cell.start) : formatTime(cell.start);
  const reason = cell.reason === null || cell.reason === undefined ? "" : `: ${cell.reason}`;
  const failed = cell.failed_reads > 0 ? `, ${cell.failed_reads} failed reads` : "";
  return `${when} ${word}${reason}${failed}${cell.provisional ? ", still counting" : ""}`;
}

/** Above this many slots the timeline drops the gaps between them (see `TimelineSection`). */
const DENSE_SLOTS = 300;

const UNIT: Readonly<Record<TimelineResolution, [string, string]>> = {
  poll: ["round", "rounds"],
  minute: ["minute", "minutes"],
  hour: ["hour", "hours"],
};

/** The timeline in words: runs of a status with the reason behind each. */
export function timelineSummary(timeline: Timeline): string {
  if (timeline.cells.length === 0) return "No reads in this range.";
  const runs: { status: string; reason: string | null; count: number }[] = [];
  for (const cell of timeline.cells) {
    const status = cell.status ?? "downloads only";
    const reason = cell.status === "up" ? null : (cell.reason ?? null);
    const last = runs.at(-1);
    if (last !== undefined && last.status === status && last.reason === reason) last.count += 1;
    else runs.push({ status, reason, count: 1 });
  }
  const [one, many] = UNIT[timeline.resolution];
  const text = runs
    .map((run) => {
      const span = `${run.status} for ${run.count} ${run.count === 1 ? one : many}`;
      return run.reason === null ? span : `${span} (${run.reason})`;
    })
    .join(", ");
  return `${timeline.cells.length} ${timeline.cells.length === 1 ? one : many} with reads, oldest first: ${text}.${
    timeline.truncated ? " Only the newest are shown." : ""
  }`;
}

/**
 * Minutes and hours sit at their place in time, with gaps where nothing was read; rounds come
 * one after another as the agent made them.
 */
function slots(timeline: Timeline): (TimelineCell | null)[] {
  const cellMs = RESOLUTIONS[timeline.resolution].cellMs;
  if (cellMs === null) return timeline.cells;
  const from = Date.parse(timeline.from);
  const count = Math.max(1, Math.ceil((Date.parse(timeline.to) - from) / cellMs));
  const placed = new Array<TimelineCell | null>(count).fill(null);
  for (const cell of timeline.cells) {
    const index = Math.floor((Date.parse(cell.start) - from) / cellMs);
    if (index >= 0 && index < count) placed[index] = cell;
  }
  return placed;
}

function TimelineSection({
  endpointId,
  name,
  resolution,
  onResolution,
}: {
  endpointId: string;
  name: string;
  resolution: TimelineResolution;
  onResolution: (next: TimelineResolution) => void;
}) {
  const api = useApiClient();
  const timeline = useQuery(timelineQuery(api, endpointId, resolution));
  const cells = timeline.data === undefined ? [] : slots(timeline.data);
  // A day of minutes is 1440 slots: with a pixel's gap and a pixel's minimum each they would
  // overflow the bar and hide its newest end. Past a few hundred, slots touch and may be
  // narrower than a pixel; runs of one status still read as bands.
  const dense = cells.length > DENSE_SLOTS;
  return (
    <section aria-labelledby="timeline-heading" className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 id="timeline-heading" className="text-heading font-semibold">
          Timeline of {name}, {RESOLUTIONS[resolution].span}
        </h3>
        <Toggle
          label="Timeline resolution"
          value={resolution}
          onChange={onResolution}
          options={(["poll", "minute", "hour"] as const).map((value) => ({
            value,
            label: RESOLUTIONS[value].label,
          }))}
        />
      </div>
      {timeline.isPending ? (
        <Skeleton className="h-6 w-full" />
      ) : timeline.data === undefined ? (
        <ErrorPanel
          title="Could not load the timeline"
          error={timeline.error}
          onRetry={() => void timeline.refetch()}
        />
      ) : (
        <>
          {/* Read on its beat, without events: a failed read keeps the bar and says so. */}
          {timeline.isRefetchError && (
            <ReadFailed
              subject="The timeline"
              shown="The bar is"
              error={timeline.error}
              readAt={timeline.dataUpdatedAt}
            />
          )}
          <div
            role="img"
            aria-label={timelineSummary(timeline.data)}
            // Cells stand on the baseline at their status's height (`CELL_HEIGHT`): the shape
            // says the status as well as the colour. No fill behind them, or the heights merge.
            className={cn("flex h-6 items-end overflow-hidden rounded-sm", !dense && "gap-px")}
          >
            {cells.map((cell, index) => {
              const status = cell?.status ?? null;
              return (
                <span
                  // biome-ignore lint/suspicious/noArrayIndexKey: a slot is its place in time
                  key={index}
                  title={cell === null ? undefined : cellTitle(cell, resolution)}
                  data-status={status ?? "none"}
                  style={{ height: `${CELL_HEIGHT[status ?? "none"]}%` }}
                  className={cn(
                    "flex-1",
                    !dense && "min-w-px",
                    status === null ? NO_DATA_FILL : STATUS_FILL[status],
                    cell?.provisional === true && "strip-provisional",
                  )}
                />
              );
            })}
          </div>
          {/* The bar's summary is read out already; this one is for the eye only. */}
          {timeline.data.cells.length === 0 && (
            <p aria-hidden="true" className="text-sm text-muted">
              No reads in this range.
            </p>
          )}
        </>
      )}
    </section>
  );
}

/** The next page of a history list; one that cannot be read says so, with a retry. */
function ShowOlder({
  query,
  noun,
}: {
  query: {
    hasNextPage: boolean;
    isFetchingNextPage: boolean;
    isFetchNextPageError: boolean;
    error: unknown;
    fetchNextPage: () => unknown;
  };
  noun: string;
}) {
  if (!query.hasNextPage) return null;
  return (
    <div className="flex flex-col items-start gap-3">
      <Button
        size="sm"
        disabled={query.isFetchingNextPage}
        onClick={() => void query.fetchNextPage()}
      >
        {query.isFetchingNextPage ? "Loading" : `Show older ${noun}`}
      </Button>
      {query.isFetchNextPageError && (
        <ErrorPanel
          title={`Could not load older ${noun}`}
          error={query.error}
          onRetry={() => void query.fetchNextPage()}
        />
      )}
    </div>
  );
}

function StatusChanges({ endpointId, name }: { endpointId: string; name: string }) {
  const api = useApiClient();
  const changes = useInfiniteQuery(statusChangesQuery(api, endpointId));
  const items: StatusChange[] = changes.data?.pages.flatMap((page) => page.items) ?? [];
  return (
    <section aria-labelledby="changes-heading" className="flex flex-col gap-3">
      <h3 id="changes-heading" className="text-heading font-semibold">
        Status changes of {name}
      </h3>
      {changes.isPending ? (
        <Skeleton className="h-16 w-full" />
      ) : changes.isError && changes.data === undefined ? (
        <ErrorPanel
          title="Could not load the status changes"
          error={changes.error}
          onRetry={() => void changes.refetch()}
        />
      ) : (
        <>
          {/* Live changes come with events; the rest of the list only with its reads. */}
          {changes.isRefetchError && (
            <ReadFailed
              subject="The status changes"
              shown="The changes below are"
              error={changes.error}
              readAt={changes.dataUpdatedAt}
            />
          )}
          {items.length === 0 ? (
            <p className="text-sm text-muted">No changes in the last 24 hours.</p>
          ) : (
            <ol
              aria-label={`Status changes of ${name}, newest first`}
              className="flex flex-col divide-y divide-line overflow-hidden rounded-md border border-line"
            >
              {items.map((change) => (
                <li
                  key={change.id}
                  className="flex flex-col gap-1 px-3 py-2.5 text-sm sm:flex-row sm:items-baseline sm:gap-4"
                >
                  <time
                    dateTime={change.at}
                    className="shrink-0 whitespace-nowrap text-muted tabular-nums"
                  >
                    {formatDateTime(change.at)}
                  </time>
                  <span className="flex shrink-0 flex-wrap items-center gap-1.5">
                    <StatusBadge status={change.from} className="font-normal" />
                    <span className="text-muted">to</span>
                    <StatusBadge status={change.to} />
                  </span>
                  <span className="min-w-0 break-words">
                    {change.reason}
                    {change.source === "staleness" && (
                      <span className="text-muted"> (no reports arrived)</span>
                    )}
                  </span>
                </li>
              ))}
            </ol>
          )}
        </>
      )}
      <ShowOlder query={changes} noun="changes" />
    </section>
  );
}

function RequestLog({
  endpointId,
  name,
  log,
  onLog,
}: {
  endpointId: string;
  name: string;
  log: RequestLogKind;
  onLog: (next: RequestLogKind) => void;
}) {
  return (
    <section aria-labelledby="log-heading" className="flex flex-col gap-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 id="log-heading" className="text-heading font-semibold">
          Request log of {name}
        </h3>
        <Toggle
          label="Request log"
          value={log}
          onChange={onLog}
          options={[
            { value: "polls", label: "Reload rounds" },
            { value: "samples", label: "Segment downloads" },
          ]}
        />
      </div>
      {log === "polls" ? (
        <PollLog endpointId={endpointId} />
      ) : (
        <SampleLog endpointId={endpointId} />
      )}
    </section>
  );
}

/**
 * What the log covers, and as of when: it is read again every minute, not moved by events, so
 * "the last hour" is the hour before that read.
 */
function LogNote({ readAt }: { readAt: number }) {
  return (
    <p className="text-sm text-muted">
      The last hour, as read at {formatTime(readAt)}. Secret values in URLs were replaced by
      REDACTED before they were stored; the headers the agent sent are never kept.
    </p>
  );
}

function LogTable({
  caption,
  headers,
  children,
}: {
  caption: string;
  headers: string[];
  children: ReactNode;
}) {
  return (
    <div className="overflow-hidden rounded-md border border-line">
      <Table>
        <TableCaption>{caption}</TableCaption>
        <TableHeader>
          <TableRow>
            {headers.map((header) => (
              <TableHead key={header} className="py-2 first:pl-3 last:pr-3">
                {header}
              </TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <tbody className="[&_tr:last-child]:border-b-0">{children}</tbody>
      </Table>
    </div>
  );
}

function PollLog({ endpointId }: { endpointId: string }) {
  const api = useApiClient();
  const polls = useInfiniteQuery(pollsQuery(api, endpointId));
  const items: Poll[] = polls.data?.pages.flatMap((page) => page.items) ?? [];
  if (polls.isPending) return <Skeleton className="h-24 w-full" />;
  if (polls.isError && polls.data === undefined) {
    return (
      <ErrorPanel
        title="Could not load the reload rounds"
        error={polls.error}
        onRetry={() => void polls.refetch()}
      />
    );
  }
  // The log has no events: a failed read on its beat leaves the hour before it, so say so.
  const failed = polls.isRefetchError && (
    <ReadFailed
      subject="The reload rounds"
      shown="The rounds below are"
      error={polls.error}
      readAt={polls.dataUpdatedAt}
    />
  );
  if (items.length === 0)
    return (
      <>
        {failed}
        <LogNote readAt={polls.dataUpdatedAt} />
        <p className="text-sm text-muted">No reload rounds in the last hour.</p>
      </>
    );
  return (
    <>
      {failed}
      <LogNote readAt={polls.dataUpdatedAt} />
      <LogTable
        caption="Reload rounds, newest first"
        headers={["Started", "Status after", "Reads", "Furthest behind", "Size", "Requests"]}
      >
        {items.map((poll) => (
          <tr
            key={`${poll.observed_at}-${poll.generation}`}
            className="border-b border-line align-top last:border-b-0"
          >
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">
              <time dateTime={poll.observed_at}>{formatTime(poll.observed_at)}</time>
            </td>
            <td className="px-3 py-2">
              <StatusBadge status={poll.status} />
            </td>
            <td className="px-3 py-2 whitespace-nowrap">
              {poll.renditions.length} read
              {poll.failed_reads > 0 && (
                <span className="text-danger">, {poll.failed_reads} failed</span>
              )}
            </td>
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">
              {poll.max_lag_ms === null || poll.max_lag_ms === undefined ? (
                <NoData />
              ) : (
                formatMs(poll.max_lag_ms)
              )}
            </td>
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">{formatBytes(poll.bytes)}</td>
            <td className="px-3 py-2">
              <details>
                <summary className="cursor-pointer font-medium whitespace-nowrap text-accent">
                  {poll.renditions.length + (poll.ladder ? 1 : 0)} requests
                </summary>
                <ul className="mt-2 flex min-w-80 flex-col gap-3">
                  {poll.ladder?.request && (
                    <li>
                      <p className="font-medium">Ladder</p>
                      <RequestDetail
                        endpointId={endpointId}
                        request={poll.ladder.request}
                        failure={poll.ladder.failure}
                      />
                    </li>
                  )}
                  {poll.renditions.map((read) => (
                    <li key={read.rendition}>
                      <RenditionReadDetail endpointId={endpointId} read={read} />
                    </li>
                  ))}
                </ul>
              </details>
            </td>
          </tr>
        ))}
      </LogTable>
      <ShowOlder query={polls} noun="rounds" />
    </>
  );
}

function RenditionReadDetail({ endpointId, read }: { endpointId: string; read: RenditionRead }) {
  const playlist = read.playlist;
  return (
    <div className="flex flex-col gap-1">
      <p className="font-mono text-xs font-medium break-all">{read.rendition}</p>
      {playlist !== null && playlist !== undefined && (
        <p className="text-xs text-muted">
          Target duration {formatMs(playlist.target_duration_ms)}, newest segment{" "}
          {playlist.newest_sequence}, {playlist.segment_count} listed
          {playlist.ended ? ", ended" : ""}
        </p>
      )}
      {read.request !== null && read.request !== undefined ? (
        <RequestDetail endpointId={endpointId} request={read.request} failure={read.failure} />
      ) : (
        read.failure && <p className="text-xs text-danger">{read.failure.detail}</p>
      )}
    </div>
  );
}

/** One request as recorded: which edge answered, how fast, and the cache headers kept. */
function RequestDetail({
  endpointId,
  request,
  failure,
}: {
  endpointId: string;
  request: RequestRecord;
  failure?: { detail: string } | null | undefined;
}) {
  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 text-xs">
      <dt className="text-muted">URL</dt>
      <dd className="flex flex-col items-start gap-1">
        <span className="font-mono break-all">{request.url}</span>
        <CopyFullUrl endpointId={endpointId} url={request.url} />
      </dd>
      <dt className="text-muted">Answer</dt>
      <dd>
        {request.status === null || request.status === undefined
          ? "No response"
          : `HTTP ${request.status}`}
        {failure && <span className="text-danger">: {failure.detail}</span>}
      </dd>
      <dt className="text-muted">Edge</dt>
      <dd className="font-mono">{request.server_ip ?? "Unknown"}</dd>
      <dt className="text-muted">Timing</dt>
      <dd>
        {request.time_to_first_byte_ms === null || request.time_to_first_byte_ms === undefined
          ? ""
          : `first byte ${formatMs(request.time_to_first_byte_ms)}, `}
        all {formatMs(request.elapsed_ms)}, {formatBytes(request.bytes)}
      </dd>
      {request.headers.map((header) => (
        <div key={header.name} className="contents">
          <dt className="font-mono text-muted">{header.name}</dt>
          <dd className="font-mono break-all">{header.value}</dd>
        </div>
      ))}
      {request.redirects.map((redirect) => (
        <div key={redirect.to} className="contents">
          <dt className="text-muted">Redirect {redirect.status}</dt>
          <dd className="font-mono break-all">{redirect.to}</dd>
        </div>
      ))}
    </dl>
  );
}

function SampleLog({ endpointId }: { endpointId: string }) {
  const api = useApiClient();
  const samples = useInfiniteQuery(samplesQuery(api, endpointId));
  const items: Sample[] = samples.data?.pages.flatMap((page) => page.items) ?? [];
  if (samples.isPending) return <Skeleton className="h-24 w-full" />;
  if (samples.isError && samples.data === undefined) {
    return (
      <ErrorPanel
        title="Could not load the segment downloads"
        error={samples.error}
        onRetry={() => void samples.refetch()}
      />
    );
  }
  // As for the reload rounds: no events, so a failed read on the beat is said.
  const failed = samples.isRefetchError && (
    <ReadFailed
      subject="The segment downloads"
      shown="The downloads below are"
      error={samples.error}
      readAt={samples.dataUpdatedAt}
    />
  );
  if (items.length === 0)
    return (
      <>
        {failed}
        <LogNote readAt={samples.dataUpdatedAt} />
        <p className="text-sm text-muted">No segment downloads in the last hour.</p>
      </>
    );
  return (
    <>
      {failed}
      <LogNote readAt={samples.dataUpdatedAt} />
      <LogTable
        caption="Segment downloads, newest first"
        headers={[
          "Started",
          "Rendition",
          "Segment",
          "Size",
          "First byte",
          "Speed",
          "Edge",
          "Answer",
          "URL",
        ]}
      >
        {items.map((sample) => (
          <tr
            key={`${sample.observed_at}-${sample.rendition}-${sample.sequence}`}
            className="border-b border-line align-top last:border-b-0"
          >
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">
              <time dateTime={sample.observed_at}>{formatTime(sample.observed_at)}</time>
            </td>
            <td className="px-3 py-2 font-mono text-xs break-all">{sample.rendition}</td>
            <td className="px-3 py-2 tabular-nums">
              {sample.sequence}
              <span className="block text-xs text-muted">
                {formatMs(sample.segment_duration_ms)}
              </span>
            </td>
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">
              {formatBytes(sample.bytes)}
            </td>
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">
              {sample.time_to_first_byte_ms === null || sample.time_to_first_byte_ms === undefined
                ? ""
                : formatMs(sample.time_to_first_byte_ms)}
            </td>
            <td className="px-3 py-2 whitespace-nowrap tabular-nums">
              {sample.speed_ratio === null || sample.speed_ratio === undefined
                ? ""
                : formatRatio(sample.speed_ratio)}
            </td>
            <td className="px-3 py-2 font-mono text-xs">{sample.request?.server_ip ?? ""}</td>
            <td className="px-3 py-2">
              {sample.failure ? (
                <span className="text-danger">{sample.failure.detail}</span>
              ) : sample.request?.status === null || sample.request?.status === undefined ? (
                ""
              ) : (
                `HTTP ${sample.request.status}`
              )}
            </td>
            <td className="px-3 py-2">
              {sample.request && <CopyFullUrl endpointId={endpointId} url={sample.request.url} />}
            </td>
          </tr>
        ))}
      </LogTable>
      <ShowOlder query={samples} noun="downloads" />
    </>
  );
}
