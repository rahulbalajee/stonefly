import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FlaskConical, LoaderCircle } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { ApiError, type ProbeTest, type ProbeTestFindings, type RequestRecord } from "@/api/client";
import { useApiClient } from "@/api/context";
import { monitoringKeys } from "@/api/monitoring";
import { giveUpAt, isFinished, probeTestQuery, startProbeTest } from "@/api/probe-tests";
import { formatMs } from "@/lib/format";
import { Button } from "./ui/button";

interface Tested {
  id: string;
  deadline: number;
  url: string;
  authProfileId: string;
}

/** Why a test could not start, in the operator's terms. */
function refusal(error: unknown): string {
  if (error instanceof ApiError) {
    if (error.status === 429 && error.code === "too_many_probe_tests") {
      return "Ten tests are already waiting or running for your team. Try again in a few seconds, once one finishes.";
    }
    if (error.status === 422 && error.fieldErrors.length > 0) {
      return `The test was refused: ${error.fieldErrors.map((e) => e.reason).join("; ")}.`;
    }
    if (error.status === 403) return "You do not have permission to run probe tests.";
    if (error.isTransient) return `The test could not start: ${error.message}. Try again.`;
    return `The test could not start: ${error.message}.`;
  }
  return error instanceof Error
    ? `The test could not start: ${error.message}.`
    : "The test could not start.";
}

/**
 * The Test button at the foot of an endpoint's group in the stream form, and what the test
 * found. It tests the URL and auth profile as typed, before anything is saved.
 */
export function EndpointTest({
  url,
  authProfileId,
  position,
}: {
  url: string;
  authProfileId: string;
  position: number;
}) {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const [tested, setTested] = useState<Tested | undefined>();
  // Polling stops at the deadline; this says so even though no read arrives to re-render.
  const [timedOut, setTimedOut] = useState(false);
  useEffect(() => {
    if (tested === undefined) return;
    const timer = setTimeout(() => setTimedOut(true), Math.max(0, tested.deadline - Date.now()));
    return () => clearTimeout(timer);
  }, [tested]);
  const start = useMutation({
    // What was sent travels as the mutation's variables. A pending mutation takes each new
    // render's options, so `url` and `authProfileId` read in `onSuccess` would be what is typed
    // when the answer lands, and a test of URL A would be filed as URL B's.
    mutationFn: (sent: { url: string; authProfileId: string }) =>
      startProbeTest(api, sent.url, sent.authProfileId),
    onSuccess: (test, sent) => {
      queryClient.setQueryData(monitoringKeys.probeTest(test.id), test);
      setTested({
        id: test.id,
        deadline: giveUpAt(test, Date.now()),
        url: sent.url,
        authProfileId: sent.authProfileId,
      });
    },
  });
  const test = useQuery({
    ...probeTestQuery(api, tested?.id ?? "", tested?.deadline ?? 0),
    enabled: tested !== undefined,
  });
  const result = tested === undefined ? undefined : test.data;
  const running = start.isPending || (result !== undefined && !isFinished(result) && !test.isError);
  const gaveUp = timedOut && result !== undefined && !isFinished(result);
  const changed =
    tested !== undefined && (tested.url !== url || tested.authProfileId !== authProfileId);
  // An outcome is the URL and auth profile's as tested. Once either is edited it says nothing
  // of what would be saved, so neither the status line nor the details pass it off as theirs:
  // a pass for URL A must not stand for a broken URL B. Back to what was tested, it holds again.
  const stale = changed && (isFinished(result) || gaveUp);
  const empty = url.trim() === "";
  const line = start.isPending
    ? "Starting the test."
    : result === undefined
      ? ""
      : stale
        ? "The URL or auth profile changed since the last test. Test again."
        : gaveUp
          ? "No result came back. Test again."
          : progress(result);
  const helpId = `endpoint-${position}-test-help`;

  return (
    <div className="flex flex-col gap-3 border-t border-line pt-4">
      <div className="flex flex-wrap items-center gap-3">
        <Button
          disabled={empty || (running && !gaveUp)}
          aria-describedby={helpId}
          onClick={() => {
            start.reset();
            setTested(undefined);
            setTimedOut(false);
            start.mutate({ url, authProfileId });
          }}
        >
          {running && !gaveUp ? (
            <LoaderCircle aria-hidden="true" className="animate-spin" />
          ) : (
            <FlaskConical aria-hidden="true" />
          )}
          {running && !gaveUp ? "Testing" : "Test this URL"}
        </Button>
        <p id={helpId} className="text-sm text-muted">
          {empty
            ? "Enter the URL to test it."
            : "An agent reads it once, with the auth profile chosen, before you save."}
        </p>
      </div>
      {/*
        One line, said once per step: the details below are read when the operator goes to
        them. Always in the accessibility tree so each step is announced; hidden while empty.
      */}
      <p role="status" className={line === "" ? "sr-only" : "text-sm"}>
        {line}
      </p>
      {start.isError && (
        <p role="alert" className="text-sm text-danger">
          {refusal(start.error)}
        </p>
      )}
      {test.isError && (
        <p role="alert" className="text-sm text-danger">
          Could not read the test's result: {test.error.message}
        </p>
      )}
      {result !== undefined && isFinished(result) && !stale && <ProbeTestOutcome test={result} />}
    </div>
  );
}

function progress(test: ProbeTest): string {
  switch (test.status) {
    case "pending":
      return "Waiting for an agent to pick the test up.";
    case "running":
      return "An agent is reading the URL.";
    case "expired":
      return "No agent ran the test within 30 seconds. Check that an agent is running, then test again.";
    case "completed":
      return test.result?.findings
        ? `Test passed: ${foundWords(test.result.findings)}.`
        : `Test failed: ${test.result?.failure?.detail ?? "the URL could not be read"}.`;
  }
}

/** What the URL turned out to be, in a few words (not `describe`: Biome takes that for a test). */
function foundWords(findings: ProbeTestFindings): string {
  const kind = findings.live === false ? "an on-demand (VOD)" : findings.live ? "a live" : "a";
  return findings.manifest === "ladder"
    ? `${kind} ladder of ${findings.renditions.length} ${findings.renditions.length === 1 ? "rendition" : "renditions"}`
    : `${kind} single rendition`;
}

function ProbeTestOutcome({ test }: { test: ProbeTest }) {
  if (test.status === "expired") return null;
  const findings = test.result?.findings;
  const failure = test.result?.failure;
  return (
    <div className="flex flex-col gap-4 rounded-md border border-line bg-surface-raised p-4">
      {failure && (
        <p className="text-sm">
          <span className="font-semibold text-danger">The test could not read the URL.</span>{" "}
          {failure.detail}
          {failure.status !== null && failure.status !== undefined
            ? ` (HTTP ${failure.status})`
            : ""}
        </p>
      )}
      {findings && <Findings findings={findings} />}
      {test.result && test.result.requests.length > 0 && (
        <Requests requests={test.result.requests} />
      )}
    </div>
  );
}

function yesNo(value: boolean | null | undefined, yes: string, no: string): string {
  return value === null || value === undefined ? "Unknown" : value ? yes : no;
}

function Findings({ findings }: { findings: ProbeTestFindings }) {
  return (
    <>
      <dl className="grid gap-x-6 gap-y-2 text-sm sm:grid-cols-3">
        <Fact term="Playlist">
          {findings.manifest === "ladder" ? "Ladder (multivariant)" : "Single rendition (media)"}
        </Fact>
        <Fact term="Live or VOD">{yesNo(findings.live, "Live", "VOD: the playlist ends")}</Fact>
        <Fact term="Target duration">
          {findings.target_duration_ms === null || findings.target_duration_ms === undefined
            ? "Unknown"
            : formatMs(findings.target_duration_ms)}
        </Fact>
        <Fact term="Program date-time">
          {yesNo(
            findings.program_date_time,
            "Yes: live-edge lag can be measured",
            "No: live-edge lag cannot be measured",
          )}
        </Fact>
        <Fact term="Encryption">
          {findings.encryption === null || findings.encryption === undefined
            ? "Unknown"
            : findings.encryption === "none"
              ? "None"
              : findings.encryption}
        </Fact>
      </dl>
      {findings.renditions.length > 0 && (
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-sm">
            <caption className="mb-1.5 text-left text-sm font-semibold">Ladder</caption>
            <thead>
              <tr className="border-b border-line-strong/45 text-label text-muted">
                <th scope="col" className="py-1.5 pr-4 font-medium">
                  Rendition
                </th>
                <th scope="col" className="py-1.5 pr-4 font-medium">
                  Bandwidth
                </th>
                <th scope="col" className="py-1.5 pr-4 font-medium">
                  Resolution
                </th>
                <th scope="col" className="py-1.5 font-medium">
                  Codecs
                </th>
              </tr>
            </thead>
            <tbody>
              {findings.renditions.map((rendition) => (
                <tr key={rendition.key} className="border-b border-line last:border-b-0">
                  <th scope="row" className="py-1.5 pr-4 font-mono text-xs font-normal break-all">
                    {rendition.key}
                  </th>
                  <td className="py-1.5 pr-4 whitespace-nowrap tabular-nums">
                    {rendition.bandwidth === null || rendition.bandwidth === undefined
                      ? ""
                      : `${(rendition.bandwidth / 1_000_000).toFixed(1)} Mbit/s`}
                  </td>
                  <td className="py-1.5 pr-4 whitespace-nowrap">{rendition.resolution ?? ""}</td>
                  <td className="py-1.5 font-mono text-xs break-all">{rendition.codecs ?? ""}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <div className="flex flex-col gap-1 text-sm">
        <p className="font-semibold">Diagnostics</p>
        {findings.diagnostics.length === 0 ? (
          <p className="text-muted">None: the playlists follow the specification.</p>
        ) : (
          <ul className="list-disc pl-5">
            {findings.diagnostics.map((warning) => (
              <li key={`${warning.line ?? ""}-${warning.message}`}>
                {warning.line === null || warning.line === undefined
                  ? ""
                  : `Line ${warning.line}: `}
                {warning.message}
              </li>
            ))}
          </ul>
        )}
        {findings.notes.length > 0 && (
          <ul className="list-disc pl-5">
            {findings.notes.map((note) => (
              <li key={note}>{note}</li>
            ))}
          </ul>
        )}
      </div>
    </>
  );
}

function Requests({ requests }: { requests: readonly RequestRecord[] }) {
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-left text-sm">
        <caption className="mb-1.5 text-left text-sm font-semibold">Timings</caption>
        <thead>
          <tr className="border-b border-line-strong/45 text-label text-muted">
            <th scope="col" className="py-1.5 pr-4 font-medium">
              Request
            </th>
            <th scope="col" className="py-1.5 pr-4 font-medium">
              Answer
            </th>
            <th scope="col" className="py-1.5 pr-4 font-medium">
              First byte
            </th>
            <th scope="col" className="py-1.5 pr-4 font-medium">
              Total
            </th>
            <th scope="col" className="py-1.5 font-medium">
              Edge
            </th>
          </tr>
        </thead>
        <tbody>
          {requests.map((request, index) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: requests are in the order they were made
            <tr key={index} className="border-b border-line last:border-b-0">
              <td className="py-1.5 pr-4 font-mono text-xs break-all">{request.url}</td>
              <td className="py-1.5 pr-4 whitespace-nowrap">
                {request.status === null || request.status === undefined
                  ? "None"
                  : `HTTP ${request.status}`}
              </td>
              <td className="py-1.5 pr-4 whitespace-nowrap tabular-nums">
                {request.time_to_first_byte_ms === null ||
                request.time_to_first_byte_ms === undefined
                  ? ""
                  : formatMs(request.time_to_first_byte_ms)}
              </td>
              <td className="py-1.5 pr-4 whitespace-nowrap tabular-nums">
                {formatMs(request.elapsed_ms)}
              </td>
              <td className="py-1.5 font-mono text-xs">{request.server_ip ?? ""}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function Fact({ term, children }: { term: string; children: ReactNode }) {
  return (
    <div className="flex flex-col gap-0.5">
      <dt className="text-label text-muted">{term}</dt>
      <dd className="font-semibold">{children}</dd>
    </div>
  );
}
