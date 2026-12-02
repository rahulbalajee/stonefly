import { CircleCheck, CircleQuestionMark, CircleX, Info, TriangleAlert } from "lucide-react";
import type { ReactNode } from "react";
import type { ChannelStatus, Check, CheckLevel, EndpointCurrentStatus } from "@/api/client";
import { formatDateTime, formatMs, formatRatio, formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";
import { NoData } from "./no-data";
import { StatusBadge } from "./status-badge";
import { Badge } from "./ui/badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "./ui/card";
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  TableRowHeader,
} from "./ui/table";

const LEVEL: Readonly<
  Record<CheckLevel, { word: string; icon: typeof CircleCheck; tone: string }>
> = {
  ok: { word: "Passing", icon: CircleCheck, tone: "text-status-up" },
  warn: { word: "Warning", icon: TriangleAlert, tone: "text-status-degraded" },
  fail: { word: "Failing", icon: CircleX, tone: "text-status-down" },
  unknown: { word: "Unknown", icon: CircleQuestionMark, tone: "text-status-unknown" },
};

function CheckVerdict({ level }: { level: CheckLevel }) {
  const { word, icon: Icon, tone } = LEVEL[level];
  return (
    <span className="inline-flex items-center gap-1.5 whitespace-nowrap">
      <Icon aria-hidden="true" className={cn("size-4 shrink-0", tone)} />
      {word}
    </span>
  );
}

/** A check's kind as words: `playlist_stalled` reads "playlist stalled". */
export function checkName(kind: string): string {
  const words = kind.replaceAll("_", " ");
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/**
 * Whether a check is an active advisory: of `advisory` severity, and warning or failing. An
 * advisory is worth knowing and harmless to playback today: it never changes the status.
 */
export function isAdvisory(check: Check): boolean {
  return check.severity === "advisory" && (check.level === "warn" || check.level === "fail");
}

/** The advisory hue's icon: its own shape and colour, never a status's. */
function AdvisoryIcon({ className }: { className?: string }) {
  return <Info aria-hidden="true" className={cn("size-4 shrink-0 text-advisory", className)} />;
}

/**
 * A row's marker for its stream's active advisories (decision D5): how many, and nothing when
 * there are none. A count only: nothing sorts, filters or asks for attention by it, so it is a
 * quiet outlined tag, never a status's tint.
 */
export function AdvisoryCount({ count }: { count: number }) {
  if (count === 0) return null;
  return (
    <Badge className="self-start">
      <AdvisoryIcon className="size-3.5" />
      {count} {count === 1 ? "advisory" : "advisories"}
    </Badge>
  );
}

function When({ at, children }: { at: string | null | undefined; children?: ReactNode }) {
  if (at === null || at === undefined)
    return <span className="text-muted">{children ?? "Not yet"}</span>;
  return <time dateTime={at}>{formatDateTime(at)}</time>;
}

/** The stream's status and why, from its worst endpoint. */
export function StreamStatusCard({ status }: { status: ChannelStatus }) {
  return (
    <Card aria-labelledby="status-heading">
      <CardHeader>
        <CardTitle id="status-heading">Status</CardTitle>
      </CardHeader>
      <CardContent className="flex flex-col gap-1.5 py-5">
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
          <StatusBadge
            status={status.status}
            className="text-2xl leading-tight font-bold [&_svg]:size-7 [&_svg]:self-center"
          />
          {status.since !== null && status.since !== undefined && (
            <span className="text-muted">
              since <When at={status.since} />
            </span>
          )}
        </div>
        <p className="break-words">{status.reason}</p>
      </CardContent>
    </Card>
  );
}

/**
 * One endpoint's status and the checks behind it, each with its evidence, in the order the
 * server picks a reason from them. Active advisories are listed apart, below the checks: they
 * never bear on the status, so they never appear beside the checks that do.
 */
export function EndpointHealth({ endpoint }: { endpoint: EndpointCurrentStatus }) {
  const headingId = `health-${endpoint.id}`;
  const agent = endpoint.assignment.agent_id;
  const advisories = endpoint.checks.filter(isAdvisory);
  const checks = endpoint.checks.filter((check) => !isAdvisory(check));
  return (
    <Card aria-labelledby={headingId}>
      <CardHeader>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <CardTitle id={headingId}>Endpoint {endpoint.name}</CardTitle>
          <StatusBadge status={endpoint.status} pill />
        </div>
        <CardDescription className="break-words">
          {endpoint.enabled ? endpoint.reason : "Paused: not probed, so its status stays unknown."}
        </CardDescription>
      </CardHeader>
      <dl className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,13rem),1fr))] gap-x-6 gap-y-3 px-5 py-4 text-sm">
        <Fact term="Status since">
          <When at={endpoint.since} />
        </Fact>
        <Fact term="Last read judged">
          {endpoint.last_observation_at === null || endpoint.last_observation_at === undefined ? (
            <span className="text-muted">Not yet</span>
          ) : (
            <time dateTime={endpoint.last_observation_at}>
              {formatTime(endpoint.last_observation_at)}
            </time>
          )}
        </Fact>
        <Fact term="Unknown without a report by">
          {endpoint.stale_after === null || endpoint.stale_after === undefined ? (
            <span className="text-muted">Not set</span>
          ) : (
            <time dateTime={endpoint.stale_after}>{formatTime(endpoint.stale_after)}</time>
          )}
        </Fact>
        <Fact term="Probed by">
          {agent === null || agent === undefined ? (
            <span className="text-muted">
              No agent
              {endpoint.assignment.unassigned_reason
                ? `: ${endpoint.assignment.unassigned_reason}`
                : ""}
            </span>
          ) : (
            <span className="font-mono text-xs break-all">{agent}</span>
          )}
        </Fact>
        <Fact term="Live-edge lag">
          {endpoint.live_edge_lag_ms === null || endpoint.live_edge_lag_ms === undefined ? (
            <NoData />
          ) : (
            formatMs(endpoint.live_edge_lag_ms)
          )}
        </Fact>
        <Fact term="Speed">
          {endpoint.speed_ratio === null || endpoint.speed_ratio === undefined ? (
            <NoData />
          ) : (
            formatRatio(endpoint.speed_ratio)
          )}
        </Fact>
      </dl>
      {endpoint.checks.length === 0 ? (
        <p className="border-t border-line px-5 py-4 text-sm text-muted">
          No checks yet: they appear with the first report.
        </p>
      ) : (
        checks.length > 0 && (
          <div className="border-t border-line">
            <Table>
              <TableCaption>Checks of endpoint {endpoint.name}</TableCaption>
              <TableHeader>
                <TableRow>
                  <TableHead>Check</TableHead>
                  <TableHead>Verdict</TableHead>
                  <TableHead>Evidence</TableHead>
                  <TableHead>Since</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {checks.map((check) => (
                  <TableRow key={`${check.kind}-${check.rendition ?? ""}`}>
                    <TableRowHeader className="py-2.5">
                      {checkName(check.kind)}
                      {check.rendition !== null && check.rendition !== undefined && (
                        <span className="block font-mono text-xs font-normal text-muted break-all">
                          {check.rendition}
                        </span>
                      )}
                    </TableRowHeader>
                    <TableCell className="py-2.5">
                      <CheckVerdict level={check.level} />
                    </TableCell>
                    <TableCell className="max-w-md py-2.5 break-words">{check.summary}</TableCell>
                    <TableCell className="py-2.5 whitespace-nowrap text-muted tabular-nums">
                      <time dateTime={check.since}>{formatTime(check.since)}</time>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        )
      )}
      {advisories.length > 0 && (
        <Advisories
          endpointId={endpoint.id}
          endpointName={endpoint.name}
          endpointHeadingId={headingId}
          advisories={advisories}
        />
      )}
    </Card>
  );
}

/**
 * An endpoint's active advisories, each with its evidence, in the server's order. The region
 * is named by its own heading and its endpoint's ("Advisories Endpoint primary"): every
 * endpoint on the page has one, and a landmark list must tell them apart.
 */
function Advisories({
  endpointId,
  endpointName,
  endpointHeadingId,
  advisories,
}: {
  endpointId: string;
  endpointName: string;
  endpointHeadingId: string;
  advisories: readonly Check[];
}) {
  const headingId = `advisories-${endpointId}`;
  return (
    <section aria-labelledby={`${headingId} ${endpointHeadingId}`} className="border-t border-line">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 px-5 pt-4 pb-3">
        <h3 id={headingId} className="inline-flex items-center gap-1.5 self-center font-semibold">
          <AdvisoryIcon />
          Advisories
        </h3>
        <p className="text-sm text-muted">
          Worth knowing, harmless to playback today. They never change the status and never notify.
        </p>
      </div>
      <Table>
        <TableCaption>Advisories of endpoint {endpointName}</TableCaption>
        <TableHeader>
          <TableRow>
            <TableHead>Advisory</TableHead>
            <TableHead>Evidence</TableHead>
            <TableHead>Since</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {advisories.map((check) => (
            <TableRow key={`${check.kind}-${check.rendition ?? ""}`}>
              <TableRowHeader className="py-2.5">
                <span className="inline-flex items-center gap-1.5">
                  <AdvisoryIcon />
                  {checkName(check.kind)}
                </span>
                {check.rendition !== null && check.rendition !== undefined && (
                  <span className="block font-mono text-xs font-normal text-muted break-all">
                    {check.rendition}
                  </span>
                )}
              </TableRowHeader>
              <TableCell className="max-w-md py-2.5 break-words">{check.summary}</TableCell>
              <TableCell className="py-2.5 whitespace-nowrap text-muted tabular-nums">
                <time dateTime={check.since}>{formatTime(check.since)}</time>
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </section>
  );
}

function Fact({ term, children }: { term: string; children: ReactNode }) {
  return (
    <div className="flex min-w-0 flex-col gap-0.5">
      <dt className="text-label text-muted">{term}</dt>
      <dd className="font-semibold tabular-nums">{children}</dd>
    </div>
  );
}
