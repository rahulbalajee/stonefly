import { CircleCheck, CircleQuestionMark, CircleX, TriangleAlert } from "lucide-react";
import type { ReactNode } from "react";
import type { ChannelStatus, CheckLevel, EndpointCurrentStatus } from "@/api/client";
import { formatDateTime, formatMs, formatRatio, formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";
import { StatusBadge } from "./status-badge";
import { Card, CardDescription, CardHeader, CardTitle } from "./ui/card";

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

function When({ at, children }: { at: string | null | undefined; children?: ReactNode }) {
  if (at === null || at === undefined)
    return <span className="text-muted">{children ?? "Not yet"}</span>;
  return <time dateTime={at}>{formatDateTime(at)}</time>;
}

/** The stream's status and why, from its worst endpoint. */
export function StreamStatusCard({ status }: { status: ChannelStatus }) {
  return (
    <Card aria-labelledby="status-heading">
      <CardHeader className="pb-5">
        <CardTitle id="status-heading">Status</CardTitle>
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
          <StatusBadge status={status.status} className="text-lg" />
          {status.since !== null && status.since !== undefined && (
            <span className="text-sm text-muted">
              since <When at={status.since} />
            </span>
          )}
        </div>
        <CardDescription className="break-words">{status.reason}</CardDescription>
      </CardHeader>
    </Card>
  );
}

/**
 * One endpoint's status and the checks behind it, each with its evidence, in the order the
 * server picks a reason from them.
 */
export function EndpointHealth({ endpoint }: { endpoint: EndpointCurrentStatus }) {
  const headingId = `health-${endpoint.id}`;
  const agent = endpoint.assignment.agent_id;
  return (
    <Card aria-labelledby={headingId}>
      <CardHeader className="pb-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <CardTitle id={headingId}>Endpoint {endpoint.name}</CardTitle>
          <StatusBadge status={endpoint.status} />
        </div>
        <CardDescription className="break-words">
          {endpoint.enabled ? endpoint.reason : "Paused: not probed, so its status stays unknown."}
        </CardDescription>
      </CardHeader>
      <dl className="grid gap-x-6 gap-y-2 px-5 pb-4 text-sm sm:grid-cols-3">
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
            <span className="text-muted">None</span>
          ) : (
            formatMs(endpoint.live_edge_lag_ms)
          )}
        </Fact>
        <Fact term="Speed">
          {endpoint.speed_ratio === null || endpoint.speed_ratio === undefined ? (
            <span className="text-muted">None</span>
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
        <div className="overflow-x-auto border-t border-line">
          <table className="w-full border-collapse text-left text-sm">
            <caption className="sr-only">Checks of endpoint {endpoint.name}</caption>
            <thead>
              <tr className="border-b border-line text-xs text-muted">
                <th scope="col" className="px-5 py-2.5 font-medium">
                  Check
                </th>
                <th scope="col" className="px-5 py-2.5 font-medium">
                  Verdict
                </th>
                <th scope="col" className="px-5 py-2.5 font-medium">
                  Evidence
                </th>
                <th scope="col" className="px-5 py-2.5 font-medium">
                  Since
                </th>
              </tr>
            </thead>
            <tbody>
              {endpoint.checks.map((check) => (
                <tr
                  key={`${check.kind}-${check.rendition ?? ""}`}
                  className="border-b border-line last:border-b-0"
                >
                  <th scope="row" className="px-5 py-2.5 align-top font-medium">
                    {checkName(check.kind)}
                    {check.rendition !== null && check.rendition !== undefined && (
                      <span className="block font-mono text-xs font-normal text-muted break-all">
                        {check.rendition}
                      </span>
                    )}
                  </th>
                  <td className="px-5 py-2.5 align-top">
                    <CheckVerdict level={check.level} />
                  </td>
                  <td className="max-w-md px-5 py-2.5 align-top break-words">{check.summary}</td>
                  <td className="px-5 py-2.5 align-top whitespace-nowrap text-muted">
                    <time dateTime={check.since}>{formatTime(check.since)}</time>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </Card>
  );
}

function Fact({ term, children }: { term: string; children: ReactNode }) {
  return (
    <div className="flex flex-col gap-0.5">
      <dt className="text-xs text-muted">{term}</dt>
      <dd>{children}</dd>
    </div>
  );
}
