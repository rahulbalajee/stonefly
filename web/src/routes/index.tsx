import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { Info, Plus, Radio } from "lucide-react";
import { useEffect, useState } from "react";
import {
  ApiError,
  type ChannelOverview,
  type Status,
  type StatusCounts,
  type StatusOverview,
} from "@/api/client";
import { useApiClient } from "@/api/context";
import { type LiveSnapshot, useLiveEvents } from "@/api/events";
import { STATUS_RANK, worstEndpoint } from "@/api/live-cache";
import { useCan } from "@/api/monitoring";
import { ATTENTION_STATUSES, attentionQuery, STATUSES, statusOverviewQuery } from "@/api/status";
import { ErrorPanel } from "@/components/error-panel";
import { LabelChips } from "@/components/label-chips";
import { LiveBanner } from "@/components/live-status";
import { NoData } from "@/components/no-data";
import { NotLive, shownAsOf, useNotLiveAsOf } from "@/components/not-live";
import { PageHeader } from "@/components/page-header";
import { ReadFailed } from "@/components/read-failed";
import { StatusAnnouncer, shownStatuses } from "@/components/status-announcer";
import { STATUS_WORD, StatusBadge, StatusIcon } from "@/components/status-badge";
import { StatusStrip, StripLegend } from "@/components/status-strip";
import { AdvisoryCount } from "@/components/stream-status";
import { type StreamColumn, StreamTable } from "@/components/stream-table";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { formatMs, formatRatio, formatShortTime, formatTime } from "@/lib/format";
import { provisionalIndex } from "@/lib/strip";
import { cn } from "@/lib/utils";

interface OverviewSearch {
  /** A label selector, `key=value` terms separated by commas, passed to the API as is. */
  labels?: string;
  /** Statuses to show, comma-separated, as the API takes them: `down,degraded`. */
  status?: string;
}

/** Statuses from the address, known ones only, in the order the filter shows them. */
function parseStatuses(raw: unknown): Status[] {
  if (typeof raw !== "string") return [];
  const wanted = new Set(raw.split(",").map((s) => s.trim()));
  return STATUSES.filter((status) => wanted.has(status));
}

export const Route = createFileRoute("/")({
  // Both filters live in the address, so a filtered view can be bookmarked and shared.
  validateSearch: (search: Record<string, unknown>): OverviewSearch => {
    const labels = search["labels"];
    const statuses = parseStatuses(search["status"]);
    return {
      ...(typeof labels === "string" && labels.trim() !== "" ? { labels: labels.trim() } : {}),
      ...(statuses.length === 0 ? {} : { status: statuses.join(",") }),
    };
  },
  component: Overview,
});

/** A rollup further behind than this leaves empty cells before the newest minutes. */
const ROLLUP_LAG_NOTE_MS = 5 * 60_000;

/** Every stream's status at a glance, kept live by the event stream. */
function Overview() {
  const canWrite = useCan("channels:write");
  // The live state itself is in the app header, where a scrolled wall still shows it.
  const live = useLiveEvents(useCan("channels:read"));
  const { labels = "", status = "" } = Route.useSearch();
  const api = useApiClient();
  // The same reads the sections below hold (one fetch each): what the page shows, to announce.
  const list = useInfiniteQuery(statusOverviewQuery(api, labels, parseStatuses(status)));
  const attention = useQuery(attentionQuery(api, labels));
  const attentionRows = attention.data?.pages.flatMap((page) => page.items);
  return (
    <div className="flex flex-col gap-6">
      <PageHeader
        title="Overview"
        description="Live stream health at a glance."
        actions={
          canWrite ? (
            <Link to="/streams/new" className={buttonVariants({ variant: "primary" })}>
              <Plus aria-hidden="true" />
              Add stream
            </Link>
          ) : undefined
        }
      />
      <LiveBanner live={live} />
      <StatusAnnouncer
        // Another label filter is another set of streams: start again from what it shows.
        key={labels}
        channels={shownStatuses(
          list.data?.pages.flatMap((page) => page.items),
          attentionRows,
        )}
        attention={
          attention.data === undefined || attentionRows === undefined
            ? undefined
            : {
                streams: attentionRows,
                complete: attention.data.complete,
                // The first page's: the earliest of the read's moments.
                asOf: attention.data.pages[0]?.as_of,
              }
        }
      />
      <NeedsAttention live={live} />
      <StreamList live={live} />
    </div>
  );
}

/** Down first, then degraded, then unknown; the API's order within each. */
function worstFirst(channels: readonly ChannelOverview[]): ChannelOverview[] {
  return channels.toSorted((a, b) => STATUS_RANK[b.status] - STATUS_RANK[a.status]);
}

/**
 * Every stream that is down, degraded or unknown, pinned above the list, worst first. The list
 * pages in creation order and a wall sees its first page only, so without this a stream
 * added later that goes down would show only as a count. Follows the label filter (a wall
 * for one customer), never the status filter. Holds up to `ATTENTION_CAP` of that set, read
 * worst status first so the cap leaves out the least bad, and says when there are more.
 */
function NeedsAttention({ live }: { live: LiveSnapshot }) {
  const { labels = "" } = Route.useSearch();
  const api = useApiClient();
  const attention = useQuery(attentionQuery(api, labels));

  // A selector the API refuses is said at the list's own field.
  if (attention.error instanceof ApiError && attention.error.status === 422) return null;
  const pages = attention.data?.pages ?? [];
  const first = pages[0];
  // An event can move a row to up before the next read takes it out.
  const rows = worstFirst(pages.flatMap((page) => page.items).filter((c) => c.status !== "up"));
  // The read stops at the cap: a status it did not read to the end means more need attention.
  const complete = attention.data?.complete ?? ATTENTION_STATUSES;
  const capped = ATTENTION_STATUSES.some((status) => !complete.includes(status));
  // The counts cover the whole label filter, so they say how many the cap leaves out.
  const total =
    capped && first !== undefined
      ? ATTENTION_STATUSES.reduce((sum, status) => sum + first.counts[status], 0)
      : rows.length;

  return (
    <Card aria-labelledby="attention-heading">
      <CardHeader className="flex-row flex-wrap items-baseline gap-x-3 gap-y-1">
        <CardTitle id="attention-heading">Needs attention</CardTitle>
        <CardDescription>Down, degraded and unknown streams, worst first.</CardDescription>
        {attention.isRefetchError && first !== undefined && (
          <div className="basis-full">
            <ReadFailed
              subject="The streams that need attention"
              shown="The streams listed, their strips, live-edge lag and speed are"
              error={attention.error}
              readAt={first.as_of}
            />
          </div>
        )}
      </CardHeader>
      {attention.isPending ? (
        <div className="p-5">
          <Skeleton className="h-8 w-full" />
        </div>
      ) : attention.isError && attention.data === undefined ? (
        <div className="p-5">
          <ErrorPanel
            title="Could not load the streams that need attention"
            error={attention.error}
            onRetry={() => void attention.refetch()}
          />
        </div>
      ) : rows.length === 0 || first === undefined ? (
        <NotLive asOf={shownAsOf(live, attention.dataUpdatedAt)}>
          <AllClear filtered={labels !== ""} />
        </NotLive>
      ) : (
        <>
          <NotLive asOf={shownAsOf(live, attention.dataUpdatedAt)}>
            <StreamTable
              rows={rows}
              columns={overviewColumns(first)}
              caption="Streams that need attention"
            />
          </NotLive>
          {capped && (
            <p className="border-t border-line bg-surface-raised/50 px-5 py-3 text-sm text-muted">
              Showing the first {rows.length} of {Math.max(total, rows.length)} streams that need
              attention. Filter the list below by status to see them all.
            </p>
          )}
        </>
      )}
    </Card>
  );
}

/**
 * Nothing needs attention. While the page is not live that is known only as of a moment, so
 * it is dimmed and says when, as every status in a `NotLive` region does: a wall scrolled past
 * the banner must never read an all-clear from before the stream stopped as current.
 */
function AllClear({ filtered }: { filtered: boolean }) {
  const asOf = useNotLiveAsOf();
  return (
    <div
      data-not-live={asOf === undefined ? undefined : ""}
      className="flex flex-col gap-0.5 px-5 py-4"
    >
      <p
        className={cn(
          "flex items-center gap-2 text-sm text-muted",
          asOf !== undefined && "opacity-60 grayscale",
        )}
      >
        <StatusIcon status="up" />
        {filtered ? "Every stream matching the filter is up." : "Every stream is up."}
      </p>
      {asOf !== undefined && <p className="text-xs text-muted">as of {formatTime(asOf)}</p>}
    </div>
  );
}

type EndpointOverview = ChannelOverview["endpoints"][number];

/**
 * When a stream's watched endpoints do not all say what the stream says, how many say what:
 * "1 of 3 endpoints unknown". A stream takes its worst endpoint's status and unknown ranks
 * below up, so without this an Up stream hides an endpoint nobody can see (its agent died,
 * or stopped reporting). Paused endpoints are left out: nobody is meant to see them.
 */
function endpointDisagreement(channel: ChannelOverview): string | undefined {
  const watched = channel.endpoints.filter((e) => e.enabled);
  const [first, ...rest] = STATUSES.filter((status) => status !== channel.status)
    .map((status) => ({ status, count: watched.filter((e) => e.status === status).length }))
    .filter(({ count }) => count > 0);
  if (first === undefined) return undefined;
  return [
    `${first.count} of ${watched.length} endpoints ${first.status}`,
    ...rest.map(({ status, count }) => `${count} ${status}`),
  ].join(", ");
}

/**
 * A measure of the stream's worst endpoint, the one its reason names: the stream's strip,
 * lag and speed all come from that one endpoint, never the largest value of each across
 * endpoints, which would mix a healthy endpoint's numbers into a failing stream's row.
 */
function Measure({
  endpoint,
  pick,
  format,
}: {
  endpoint: EndpointOverview | undefined;
  pick: (endpoint: EndpointOverview) => number | null | undefined;
  format: (value: number) => string;
}) {
  const value = endpoint === undefined ? undefined : pick(endpoint);
  if (endpoint === undefined || value === null || value === undefined) return <NoData />;
  return <span title={`${endpoint.name}: ${format(value)}`}>{format(value)}</span>;
}

function overviewColumns(page: StatusOverview): StreamColumn<ChannelOverview>[] {
  const openFrom = provisionalIndex(page.strip_start, page.strip_provisional_from);
  return [
    {
      header: "Status",
      cell: (channel) => <StatusBadge status={channel.status} />,
    },
    {
      header: "Stream",
      cell: (channel) => (
        <div className="flex min-w-36 flex-col gap-1.5">
          <Link
            to="/streams/$id"
            params={{ id: channel.id }}
            className="self-start font-semibold text-accent underline-offset-4 hover:underline"
          >
            {channel.name}
          </Link>
          {Object.keys(channel.labels).length > 0 && <LabelChips labels={channel.labels} />}
          <AdvisoryCount count={channel.advisory_count} />
        </div>
      ),
    },
    {
      header: "Reason",
      className: "max-w-sm break-words text-sm text-muted",
      cell: (channel) => {
        const disagreement = endpointDisagreement(channel);
        return (
          <div className="flex flex-col gap-1">
            <span>{channel.reason}</span>
            {disagreement !== undefined && (
              <span className="font-semibold text-foreground">{disagreement}</span>
            )}
          </div>
        );
      },
    },
    {
      header: "Last hour",
      className: "min-w-48",
      cell: (channel) => {
        const worst = worstEndpoint(channel.endpoints);
        return (
          <div className="flex flex-col gap-1">
            <StatusStrip
              cells={worst?.strip ?? []}
              start={page.strip_start}
              provisionalFrom={openFrom}
            />
            {/* Which endpoint, once there is a choice: the strip, lag and speed are its. */}
            {worst !== undefined && channel.endpoints.length > 1 && (
              <span className="text-xs text-muted">{worst.name}</span>
            )}
          </div>
        );
      },
    },
    {
      header: "Live-edge lag",
      className: "whitespace-nowrap tabular-nums",
      cell: (channel) => (
        <Measure
          endpoint={worstEndpoint(channel.endpoints)}
          pick={(e) => e.live_edge_lag_ms}
          format={formatMs}
        />
      ),
    },
    {
      header: "Speed",
      className: "whitespace-nowrap tabular-nums",
      cell: (channel) => (
        <Measure
          endpoint={worstEndpoint(channel.endpoints)}
          pick={(e) => e.speed_ratio}
          format={formatRatio}
        />
      ),
    },
  ];
}

function StreamList({ live }: { live: LiveSnapshot }) {
  const { labels = "", status = "" } = Route.useSearch();
  const statuses = parseStatuses(status);
  const navigate = Route.useNavigate();
  const api = useApiClient();
  const list = useInfiniteQuery(statusOverviewQuery(api, labels, statuses));
  const [filter, setFilter] = useState(labels);

  // Follow the address when it changes under the form (back and forward buttons).
  useEffect(() => setFilter(labels), [labels]);

  const search = (next: { labels?: string; statuses?: readonly Status[] }): OverviewSearch => {
    const nextLabels = (next.labels ?? labels).trim();
    const nextStatuses = next.statuses ?? statuses;
    return {
      ...(nextLabels === "" ? {} : { labels: nextLabels }),
      ...(nextStatuses.length === 0 ? {} : { status: nextStatuses.join(",") }),
    };
  };
  const applyFilter = (value: string) => void navigate({ search: search({ labels: value }) });

  // A selector the API refuses is the operator's typing, not an outage: say so at the field.
  const selectorErrors =
    list.error instanceof ApiError && list.error.status === 422
      ? list.error.fieldErrors.map((e) => e.reason)
      : [];
  const first = list.data?.pages[0];
  const channels = list.data?.pages.flatMap((page) => page.items) ?? [];
  const filtered = labels !== "" || statuses.length > 0;

  return (
    <Card id="streams" aria-labelledby="streams-heading" className="scroll-mt-24">
      <CardHeader className="gap-4">
        <CardTitle id="streams-heading">Streams</CardTitle>
        <StatusFilter
          counts={first?.counts}
          selected={statuses}
          onChange={(next) => void navigate({ search: search({ statuses: next }) })}
        />
        <search>
          <form
            aria-label="Filter streams"
            className="flex flex-wrap items-start gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              applyFilter(filter);
            }}
          >
            <Field
              path="labels-filter"
              label="Filter by labels"
              description="key=value terms separated by commas; every term must match."
              errors={selectorErrors}
              className="min-w-0 flex-1 basis-64"
            >
              {(control) => (
                <Input
                  {...control}
                  value={filter}
                  placeholder="customer=Example Sports,tier=premium"
                  autoComplete="off"
                  spellCheck={false}
                  onChange={(event) => setFilter(event.target.value)}
                />
              )}
            </Field>
            {/* Aligns the buttons with the input, below its label, at any text size. */}
            <div className="flex gap-2 sm:mt-[calc(1.25rem+0.375rem)]">
              <Button type="submit">Filter</Button>
              {labels !== "" && (
                <Button
                  variant="ghost"
                  onClick={() => {
                    setFilter("");
                    applyFilter("");
                  }}
                >
                  Clear filter
                </Button>
              )}
            </div>
          </form>
        </search>
        {first !== undefined && <RollupNote page={first} />}
        {list.isRefetchError && first !== undefined && (
          <ReadFailed
            subject="The streams"
            shown="The list, its strips, live-edge lag and speed are"
            error={list.error}
            readAt={first.as_of}
          />
        )}
      </CardHeader>
      {list.isPending ? (
        <div className="flex flex-col gap-2 p-5">
          <Skeleton className="h-8 w-full" />
          <Skeleton className="h-8 w-full" />
          <Skeleton className="h-8 w-full" />
        </div>
      ) : list.isError && list.data === undefined ? (
        selectorErrors.length > 0 ? null : (
          <div className="p-5">
            <ErrorPanel
              title="Could not load the streams"
              error={list.error}
              onRetry={() => void list.refetch()}
            />
          </div>
        )
      ) : channels.length === 0 || first === undefined ? (
        <EmptyStreams filtered={filtered} />
      ) : (
        <>
          <StripLegend className="px-5 py-2.5" />
          <NotLive asOf={shownAsOf(live, list.dataUpdatedAt)}>
            <StreamTable rows={channels} columns={overviewColumns(first)} />
          </NotLive>
          <CardFooter>
            <p className="text-sm text-muted">
              Showing {channels.length} {channels.length === 1 ? "stream" : "streams"}
              {list.hasNextPage ? ", more to load" : ""}
            </p>
            {list.hasNextPage && (
              <Button
                size="sm"
                disabled={list.isFetchingNextPage}
                onClick={() => void list.fetchNextPage()}
              >
                {list.isFetchingNextPage ? "Loading" : "Show more"}
              </Button>
            )}
          </CardFooter>
          {list.isFetchNextPageError && (
            <div className="px-5 pb-5">
              <ErrorPanel
                title="Could not load more streams"
                error={list.error}
                onRetry={() => void list.fetchNextPage()}
              />
            </div>
          )}
        </>
      )}
    </Card>
  );
}

/**
 * The counts by status, which are also the status filter: each toggles its status in the
 * address. The counts cover every page and ignore the status filter, so they stay put while
 * the operator narrows the list.
 */
function StatusFilter({
  counts,
  selected,
  onChange,
}: {
  counts: StatusCounts | undefined;
  selected: readonly Status[];
  onChange: (next: Status[]) => void;
}) {
  const total =
    counts === undefined ? undefined : STATUSES.reduce((sum, status) => sum + counts[status], 0);
  // The address puts them in the filter's own order (validateSearch).
  const toggle = (status: Status) =>
    onChange(
      selected.includes(status) ? selected.filter((s) => s !== status) : [...selected, status],
    );
  const pill = (pressed: boolean) =>
    cn(
      "h-auto min-h-10 gap-2 px-3.5 py-1.5",
      pressed &&
        "border-accent bg-accent-soft text-foreground ring-1 ring-accent hover:bg-accent-soft",
    );
  const count =
    "min-w-6 rounded-full bg-surface-raised px-1.5 text-center text-sm font-bold tabular-nums";
  return (
    <fieldset className="flex min-w-0 flex-wrap gap-2">
      <legend className="sr-only">Filter by status</legend>
      <Button
        aria-pressed={selected.length === 0}
        className={pill(selected.length === 0)}
        onClick={() => onChange([])}
      >
        All <span className={count}>{total ?? ""}</span>
      </Button>
      {STATUSES.map((status) => (
        <Button
          key={status}
          aria-pressed={selected.includes(status)}
          className={pill(selected.includes(status))}
          onClick={() => toggle(status)}
        >
          <StatusIcon status={status} />
          {STATUS_WORD[status]} <span className={count}>{counts?.[status] ?? ""}</span>
        </Button>
      ))}
    </fieldset>
  );
}

/** Says when the minute history lags, so empty cells are not read as missing probes. */
function RollupNote({ page }: { page: StatusOverview }) {
  const lag = page.rollup_lag_ms;
  if (lag !== null && lag !== undefined && lag <= ROLLUP_LAG_NOTE_MS) return null;
  return (
    <p className="flex items-start gap-2 text-sm text-muted">
      <Info className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
      {lag === null || lag === undefined
        ? "The minute history has not been rolled up yet: only the newest minutes of each strip have cells."
        : `The minute history is ${formatMs(lag)} behind: minutes before ${formatShortTime(
            page.strip_provisional_from,
          )} may show as empty until it catches up.`}
    </p>
  );
}

function EmptyStreams({ filtered }: { filtered: boolean }) {
  const canWrite = useCan("channels:write");
  return (
    <div className="flex flex-col items-center gap-3 px-5 py-12 text-center">
      <Radio className="size-8 text-muted" aria-hidden="true" />
      <p className="font-medium">
        {filtered ? "No streams match these filters" : "No streams are monitored yet"}
      </p>
      <p className="max-w-md text-sm text-muted">
        {filtered
          ? "Check the filters, or clear them to see every stream."
          : "Streams you add appear here with their live status."}
      </p>
      {!filtered && canWrite && (
        <Link to="/streams/new" className={buttonVariants({ variant: "primary" })}>
          <Plus aria-hidden="true" />
          Add stream
        </Link>
      )}
    </div>
  );
}
