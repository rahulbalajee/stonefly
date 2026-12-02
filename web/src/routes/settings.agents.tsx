import { useInfiniteQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";
import { CircleCheck, CircleMinus, Server, TriangleAlert } from "lucide-react";
import { type Agent, ApiError } from "@/api/client";
import { useApiClient } from "@/api/context";
import { agentListQuery } from "@/api/monitoring";
import { ErrorPanel } from "@/components/error-panel";
import { NotLive, useNotLiveAsOf } from "@/components/not-live";
import { PageHeader } from "@/components/page-header";
import { ReadFailed } from "@/components/read-failed";
import { Button } from "@/components/ui/button";
import { Card, CardFooter } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  TableRowHeader,
} from "@/components/ui/table";
import { formatDateTime, formatMs, formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";

type LiveFilter = "" | "true" | "false";

interface AgentsSearch {
  /** `true`: live agents only; `false`: only those no longer seen. A boolean, so `?live=true`. */
  live?: boolean;
}

export const Route = createFileRoute("/settings/agents")({
  validateSearch: (search: Record<string, unknown>): AgentsSearch => {
    const live = String(search["live"]);
    return live === "true" || live === "false" ? { live: live === "true" } : {};
  },
  component: Agents,
});

const FILTERS: readonly { value: LiveFilter; label: string }[] = [
  { value: "", label: "All" },
  { value: "true", label: "Live" },
  { value: "false", label: "Not live" },
];

/** A clock this far off the server's makes timestamps from the agent worth a second look. */
const LARGE_OFFSET_MS = 1_000;

function Agents() {
  const search = Route.useSearch();
  const live: LiveFilter = search.live === undefined ? "" : search.live ? "true" : "false";
  const navigate = Route.useNavigate();
  const api = useApiClient();
  const list = useInfiniteQuery(agentListQuery(api, live));
  // Each page is read at its own moment ("Show more" much later than the first): an agent's
  // "ago" counts from the read that brought it.
  const agents =
    list.data?.pages.flatMap((page) => page.items.map((agent) => ({ agent, asOf: page.as_of }))) ??
    [];
  // The earliest moment of the last good read: a re-read starts again from the first page.
  const first = list.data?.pages[0];
  const forbidden = list.error instanceof ApiError && list.error.status === 403;

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        level="h2"
        title="Agents"
        description="The probe processes that read the streams: where they run, when each was last heard from, and how much each carries. A restarted agent registers as a new one."
      />
      <fieldset className="inline-flex min-w-0 flex-wrap gap-0.5 self-start rounded-md border border-line-strong/45 bg-surface p-0.5 shadow-xs">
        <legend className="sr-only">Show agents</legend>
        {FILTERS.map((filter) => (
          <Button
            key={filter.value}
            size="sm"
            variant={filter.value === live ? "primary" : "ghost"}
            className="h-7 rounded-sm px-2.5 shadow-none"
            aria-pressed={filter.value === live}
            onClick={() =>
              void navigate({
                search: filter.value === "" ? {} : { live: filter.value === "true" },
              })
            }
          >
            {filter.label}
          </Button>
        ))}
      </fieldset>
      {/*
        Agents have no live events: the read every 15 s is all that moves "Live" and "last
        seen". One that fails keeps the rows, so say they are the last read's, or a dead agent
        stays Live, seconds ago, on the wall.
      */}
      {list.isRefetchError && first !== undefined && !forbidden && (
        <ReadFailed
          subject="The agents"
          shown="The list is"
          error={list.error}
          readAt={first.as_of}
        />
      )}
      <Card>
        {list.isPending ? (
          <div className="flex flex-col gap-2 p-5">
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
          </div>
        ) : forbidden ? (
          <p className="p-5 text-sm text-muted">
            Viewing agents needs the agents:read permission. Ask an administrator for it.
          </p>
        ) : list.isError && list.data === undefined ? (
          <div className="p-5">
            <ErrorPanel
              title="Could not load the agents"
              error={list.error}
              onRetry={() => void list.refetch()}
            />
          </div>
        ) : agents.length === 0 ? (
          <div className="flex flex-col items-center gap-3 px-5 py-12 text-center">
            <Server className="size-8 text-muted" aria-hidden="true" />
            <p className="font-medium">
              {live === ""
                ? "No agents have registered"
                : live === "true"
                  ? "No agent is live"
                  : "Every agent is live"}
            </p>
            <p className="max-w-md text-sm text-muted">
              {live === "true"
                ? "Without a live agent no stream is probed, and every status turns unknown."
                : "Agents register when they start, with an agent token."}
            </p>
          </div>
        ) : (
          <>
            <div>
              {/*
                After a failed read the rows are the last read's: each agent's liveness is
                dimmed and says as of when, as a stream's status does while the page is not
                live, so a wall zoomed past the sentence above still shows it on every row.
              */}
              <NotLive
                asOf={
                  list.isRefetchError && first !== undefined ? Date.parse(first.as_of) : undefined
                }
              >
                <Table>
                  <TableCaption>Agents</TableCaption>
                  <TableHeader>
                    <TableRow>
                      {[
                        "Agent",
                        "Region",
                        "Live",
                        "Last seen",
                        "Endpoints assigned",
                        "Clock offset",
                        "Version",
                      ].map((header) => (
                        <TableHead key={header}>{header}</TableHead>
                      ))}
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {agents.map(({ agent, asOf }) => (
                      <AgentRow key={agent.id} agent={agent} asOf={asOf} />
                    ))}
                  </TableBody>
                </Table>
              </NotLive>
            </div>
            <CardFooter>
              <p className="text-sm text-muted">
                Showing {agents.length} {agents.length === 1 ? "agent" : "agents"}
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
                  title="Could not load more agents"
                  error={list.error}
                  onRetry={() => void list.fetchNextPage()}
                />
              </div>
            )}
          </>
        )}
      </Card>
    </div>
  );
}

/** How long before its page was read, on the server's clock: no skew from this machine. */
function seenAgo(lastSeen: string, asOf: string): string {
  const ms = Date.parse(asOf) - Date.parse(lastSeen);
  return Number.isFinite(ms) && ms >= 0 ? `${formatMs(ms)} ago` : "";
}

function AgentRow({ agent, asOf }: { agent: Agent; asOf: string }) {
  const offset = agent.clock_offset_ms;
  const large = offset !== null && offset !== undefined && Math.abs(offset) > LARGE_OFFSET_MS;
  const notLiveAsOf = useNotLiveAsOf();
  // Drawn as a status badge is (`StatusBadge`): in the not-live tokens, with its moment.
  const notLive = notLiveAsOf !== undefined;
  const liveness = (
    <span
      className={cn(
        "inline-flex items-center gap-1.5 font-semibold whitespace-nowrap",
        notLive && "text-muted",
      )}
    >
      {agent.live ? (
        <CircleCheck
          aria-hidden="true"
          className={cn("size-4", notLive ? "text-stale" : "text-status-up")}
        />
      ) : (
        <CircleMinus
          aria-hidden="true"
          className={cn("size-4", notLive ? "text-stale" : "text-status-unknown")}
        />
      )}
      {agent.live ? "Live" : "Not seen lately"}
    </span>
  );
  return (
    <TableRow>
      <TableRowHeader>
        {agent.name}
        <span className="block font-mono text-xs font-normal text-muted break-all">{agent.id}</span>
      </TableRowHeader>
      <TableCell className="font-mono text-xs leading-6">{agent.region}</TableCell>
      <TableCell>
        {notLiveAsOf === undefined ? (
          liveness
        ) : (
          <span data-not-live="" className="inline-flex flex-col items-start gap-0.5">
            {liveness}
            <span className="text-xs whitespace-nowrap text-muted">
              as of {formatTime(notLiveAsOf)}
            </span>
          </span>
        )}
      </TableCell>
      <TableCell className="whitespace-nowrap tabular-nums">
        <time dateTime={agent.last_seen_at} title={formatDateTime(agent.last_seen_at)}>
          {formatTime(agent.last_seen_at)}
        </time>
        <span className="block text-xs text-muted">{seenAgo(agent.last_seen_at, asOf)}</span>
      </TableCell>
      <TableCell className="tabular-nums">{agent.assigned_endpoints}</TableCell>
      <TableCell className={cn("whitespace-nowrap tabular-nums", large && "font-semibold")}>
        {offset === null || offset === undefined ? (
          <span className="text-muted">Not measured</span>
        ) : (
          <span className="inline-flex items-center gap-1.5">
            {large && <TriangleAlert aria-hidden="true" className="size-4 text-status-degraded" />}
            {offset === 0
              ? "In step"
              : `${formatMs(Math.abs(offset))} ${offset > 0 ? "ahead" : "behind"}`}
            {large && <span className="sr-only">, large</span>}
          </span>
        )}
      </TableCell>
      <TableCell className="font-mono text-xs leading-6">{agent.version}</TableCell>
    </TableRow>
  );
}
