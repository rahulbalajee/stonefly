import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { Pause, Pencil, Play, Trash2 } from "lucide-react";
import { useState } from "react";
import {
  ApiError,
  type Channel,
  type ChannelStatus,
  type Endpoint,
  type TimelineResolution,
  unwrap,
} from "@/api/client";
import { useApiClient } from "@/api/context";
import { useLiveEvents } from "@/api/events";
import {
  channelEndpointsQuery,
  channelQuery,
  monitoringKeys,
  useAuthProfilesAll,
  useCan,
  useProbeProfiles,
} from "@/api/monitoring";
import { channelStatusQuery } from "@/api/status";
import { useVersionedDelete } from "@/api/versioned-delete";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { EndpointHistory, type RequestLogKind } from "@/components/endpoint-history";
import { ErrorPanel } from "@/components/error-panel";
import { LabelChips } from "@/components/label-chips";
import { LiveBanner } from "@/components/live-status";
import { NotLive, shownAsOf } from "@/components/not-live";
import { Crumb, PageHeader } from "@/components/page-header";
import { ReadFailed } from "@/components/read-failed";
import { StatusAnnouncer } from "@/components/status-announcer";
import { StatusBadge } from "@/components/status-badge";
import { StreamGone } from "@/components/stream-gone";
import { EndpointHealth, StreamStatusCard } from "@/components/stream-status";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { formatDateTime } from "@/lib/format";

interface DetailSearch {
  /** The endpoint whose history is shown; the first one when absent. */
  endpoint?: string;
  resolution?: TimelineResolution;
  log?: RequestLogKind;
}

const RESOLUTION_VALUES: readonly TimelineResolution[] = ["poll", "minute", "hour"];

export const Route = createFileRoute("/streams/$id")({
  // What the history shows lives in the address, so a view of an incident can be shared.
  validateSearch: (search: Record<string, unknown>): DetailSearch => {
    const { endpoint, resolution, log } = search;
    return {
      ...(typeof endpoint === "string" && endpoint !== "" ? { endpoint } : {}),
      ...(RESOLUTION_VALUES.includes(resolution as TimelineResolution)
        ? { resolution: resolution as TimelineResolution }
        : {}),
      ...(log === "polls" || log === "samples" ? { log } : {}),
    };
  },
  component: StreamDetail,
});

/**
 * One stream: its status and the checks behind it, each endpoint's history and request log,
 * then its configuration and the endpoints it is watched at. Statuses move live.
 */
function StreamDetail() {
  const { id } = Route.useParams();
  const api = useApiClient();
  const channel = useQuery(channelQuery(api, id));
  const endpoints = useQuery(channelEndpointsQuery(api, id));
  const status = useQuery(channelStatusQuery(api, id));
  // The live state itself is in the app header, where a scrolled wall still shows it.
  const live = useLiveEvents(useCan("channels:read"));
  const asOf = shownAsOf(live, status.dataUpdatedAt);

  if (channel.isPending) {
    return (
      <div className="flex flex-col gap-4">
        <Skeleton className="h-10 w-72" />
        <Skeleton className="h-40 w-full" />
      </div>
    );
  }
  // Gone is gone, whenever it is read. Any other failure takes the page only when nothing was
  // read yet: after a good read, one failed re-read (a focus, a failover) keeps what is shown.
  if (channel.isError && channel.error instanceof ApiError && channel.error.status === 404) {
    return <StreamGone />;
  }
  if (channel.data === undefined) {
    return (
      <ErrorPanel
        title="Could not load this stream"
        error={channel.error}
        onRetry={() => void channel.refetch()}
      />
    );
  }
  return (
    <div className="flex flex-col gap-6">
      <StreamHeader channel={channel.data} />
      {channel.isRefetchError && (
        <ReadFailed
          subject="This stream"
          shown="Its name and labels are"
          error={channel.error}
          readAt={channel.dataUpdatedAt}
        />
      )}
      <LiveBanner live={live} />
      <StatusAnnouncer channels={status.data === undefined ? undefined : [status.data]} />
      {status.isPending ? (
        <Skeleton className="h-28 w-full" />
      ) : status.data === undefined ? (
        <ErrorPanel
          title="Could not load this stream's status"
          error={status.error}
          onRetry={() => void status.refetch()}
        />
      ) : (
        <>
          {/* One failed read in the background takes nothing away from what is shown. */}
          {status.isRefetchError && (
            <ReadFailed
              subject="This stream's status"
              shown="The checks below are"
              error={status.error}
              readAt={status.dataUpdatedAt}
            />
          )}
          <StreamHealth status={status.data} asOf={asOf} />
        </>
      )}
      <Card aria-labelledby="endpoints-heading">
        <CardHeader className="pb-3">
          <CardTitle id="endpoints-heading">Endpoints</CardTitle>
          <CardDescription>The URLs this stream is watched at.</CardDescription>
        </CardHeader>
        {endpoints.isPending ? (
          <div className="p-5">
            <Skeleton className="h-16 w-full" />
          </div>
        ) : endpoints.data === undefined ? (
          <div className="p-5">
            <ErrorPanel
              title="Could not load the endpoints"
              error={endpoints.error}
              onRetry={() => void endpoints.refetch()}
            />
          </div>
        ) : (
          <>
            {endpoints.isRefetchError && (
              <div className="px-5 pb-3">
                <ReadFailed
                  subject="The endpoints"
                  shown="The table is"
                  error={endpoints.error}
                  readAt={endpoints.dataUpdatedAt}
                />
              </div>
            )}
            {endpoints.data.length === 0 ? (
              <p className="px-5 pb-5 text-sm text-muted">This stream has no endpoints yet.</p>
            ) : (
              <NotLive asOf={asOf}>
                <EndpointTable endpoints={endpoints.data} status={status.data} />
              </NotLive>
            )}
          </>
        )}
      </Card>
      <p className="text-sm text-muted">
        Last changed{" "}
        <time dateTime={channel.data.updated_at}>{formatDateTime(channel.data.updated_at)}</time>
      </p>
    </div>
  );
}

function StreamHealth({ status, asOf }: { status: ChannelStatus; asOf: number | undefined }) {
  const search = Route.useSearch();
  const navigate = Route.useNavigate();
  const selected =
    status.endpoints.find((e) => e.id === search.endpoint)?.id ?? status.endpoints[0]?.id;
  return (
    <>
      <NotLive asOf={asOf}>
        <StreamStatusCard status={status} />
        {status.endpoints.map((endpoint) => (
          <EndpointHealth key={endpoint.id} endpoint={endpoint} />
        ))}
      </NotLive>
      {/* History is what happened, so it is never shown as out of date. */}
      {selected !== undefined && (
        <EndpointHistory
          endpoints={status.endpoints}
          endpointId={selected}
          resolution={search.resolution ?? "poll"}
          log={search.log ?? "polls"}
          onChange={(next) =>
            void navigate({ search: (current) => ({ ...current, ...next }), replace: true })
          }
        />
      )}
    </>
  );
}

function StreamHeader({ channel }: { channel: Channel }) {
  const canWrite = useCan("channels:write");
  return (
    <PageHeader
      title={channel.name}
      description={<LabelChips labels={channel.labels} emptyText="No labels" className="mt-2" />}
      breadcrumb={
        <Crumb>
          <Link to="/">Overview</Link>
        </Crumb>
      }
      actions={
        canWrite ? (
          <>
            <Link
              to="/streams/$id/edit"
              params={{ id: channel.id }}
              className={buttonVariants({ variant: "outline" })}
            >
              <Pencil aria-hidden="true" />
              Edit
            </Link>
            <DeleteStream channel={channel} />
          </>
        ) : undefined
      }
    />
  );
}

function DeleteStream({ channel }: { channel: Channel }) {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [open, setOpen] = useState(false);
  const remove = useVersionedDelete({
    shown: channel,
    readLatest: () => queryClient.fetchQuery({ ...channelQuery(api, channel.id), staleTime: 0 }),
    remove: async (version) =>
      unwrap(
        await api.DELETE("/api/v1/channels/{id}", {
          params: { path: { id: channel.id }, query: { version } },
        }),
      ),
    onDeleted: async () => {
      queryClient.removeQueries({ queryKey: monitoringKeys.channel(channel.id) });
      queryClient.removeQueries({ queryKey: monitoringKeys.channelEndpoints(channel.id) });
      await queryClient.invalidateQueries({ queryKey: monitoringKeys.channels });
      await navigate({ to: "/" });
    },
  });

  return (
    <>
      <Button variant="danger" onClick={() => setOpen(true)}>
        <Trash2 aria-hidden="true" />
        Delete
      </Button>
      <ConfirmDialog
        open={open}
        onOpenChange={(next) => {
          setOpen(next);
          if (!next) remove.reset();
        }}
        title={`Delete ${remove.target.name}?`}
        description="Its endpoints stop being probed. Their history is kept."
        confirmLabel={remove.conflict ? "Delete anyway" : "Delete stream"}
        busy={remove.deleting || remove.reading}
        busyLabel={remove.reading ? "Loading the latest version" : "Deleting"}
        onConfirm={remove.confirm}
        error={
          remove.error === null ? undefined : (
            <p role="alert" className="text-sm text-danger">
              {!remove.conflict
                ? remove.error.message
                : remove.reading
                  ? "Someone changed this stream after you opened it. Loading the latest version."
                  : "Someone changed this stream after you opened it. The latest version is loaded; delete again to remove it anyway."}
            </p>
          )
        }
      />
    </>
  );
}

function EndpointTable({
  endpoints,
  status,
}: {
  endpoints: readonly Endpoint[];
  status: ChannelStatus | undefined;
}) {
  const canReadProfiles = useCan("auth_profiles:read");
  const canWrite = useCan("channels:write");
  const authProfiles = useAuthProfilesAll(canReadProfiles);
  const probeProfiles = useProbeProfiles();
  const profileName = (id: string | null | undefined) => {
    if (id === null || id === undefined) return "None";
    return authProfiles.data?.find((p) => p.id === id)?.name ?? "Set";
  };
  const probeName = (id: string) => probeProfiles.data?.find((p) => p.id === id)?.name ?? "";
  const statusOf = (id: string) => status?.endpoints.find((e) => e.id === id)?.status;

  return (
    <div className="overflow-x-auto">
      <table className="w-full border-collapse text-left text-sm">
        <caption className="sr-only">Endpoints</caption>
        <thead>
          <tr className="border-y border-line text-xs text-muted">
            <th scope="col" className="px-5 py-2.5 font-medium">
              Name
            </th>
            <th scope="col" className="px-5 py-2.5 font-medium">
              Status
            </th>
            <th scope="col" className="px-5 py-2.5 font-medium">
              URL
            </th>
            <th scope="col" className="px-5 py-2.5 font-medium">
              Auth profile
            </th>
            <th scope="col" className="px-5 py-2.5 font-medium">
              Probe profile
            </th>
            <th scope="col" className="px-5 py-2.5 font-medium">
              Probing
            </th>
          </tr>
        </thead>
        <tbody>
          {endpoints.map((endpoint) => {
            const shown = statusOf(endpoint.id);
            return (
              <tr key={endpoint.id} className="border-b border-line last:border-b-0">
                <th scope="row" className="px-5 py-3 align-top font-medium">
                  {endpoint.name}
                  {Object.keys(endpoint.labels).length > 0 && (
                    <LabelChips labels={endpoint.labels} className="mt-1.5 font-normal" />
                  )}
                </th>
                <td className="px-5 py-3 align-top">
                  {shown === undefined ? (
                    <span className="text-muted">Loading</span>
                  ) : (
                    <StatusBadge status={shown} />
                  )}
                </td>
                <td className="max-w-md px-5 py-3 align-top font-mono text-xs break-all">
                  {endpoint.source.url}
                </td>
                <td className="px-5 py-3 align-top">{profileName(endpoint.auth_profile_id)}</td>
                <td className="px-5 py-3 align-top capitalize">
                  {probeName(endpoint.probe_profile_id)}
                </td>
                <td className="px-5 py-3 align-top">
                  {canWrite ? (
                    <PauseToggle endpoint={endpoint} />
                  ) : endpoint.enabled ? (
                    "On"
                  ) : (
                    "Paused"
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/**
 * Pausing is the endpoint's `enabled` flag. The version sent is the one of the latest read of
 * the endpoints; after a conflict that read is refreshed, and the toggle waits for it, so the
 * retry carries a version read after the conflict and the operator sees what changed first.
 */
function PauseToggle({ endpoint }: { endpoint: Endpoint }) {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const endpoints = useQuery(channelEndpointsQuery(api, endpoint.channel_id));
  const toggle = useMutation({
    mutationFn: async (enabled: boolean) =>
      unwrap(
        await api.PATCH("/api/v1/endpoints/{id}", {
          params: { path: { id: endpoint.id } },
          body: { enabled, version: endpoint.version },
        }),
      ),
    // Not awaited: the conflict shows at once, while the latest version loads.
    onSettled: () => {
      void queryClient.invalidateQueries({
        queryKey: monitoringKeys.channelEndpoints(endpoint.channel_id),
      });
      void queryClient.invalidateQueries({
        queryKey: monitoringKeys.channelStatus(endpoint.channel_id),
      });
      void queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    },
  });
  const conflict = toggle.error instanceof ApiError && toggle.error.isVersionConflict;
  const refreshing = endpoints.isFetching;
  return (
    <div className="flex flex-col items-start gap-1.5">
      <span>{endpoint.enabled ? "On" : "Paused"}</span>
      <Button
        size="sm"
        disabled={toggle.isPending || refreshing}
        onClick={() => toggle.mutate(!endpoint.enabled)}
      >
        {endpoint.enabled ? <Pause aria-hidden="true" /> : <Play aria-hidden="true" />}
        {endpoint.enabled ? `Pause ${endpoint.name}` : `Resume ${endpoint.name}`}
      </Button>
      {toggle.isError && (
        <p role="alert" className="max-w-56 text-sm text-danger">
          {conflict
            ? refreshing
              ? "Someone changed this endpoint. Loading the latest version."
              : "Someone changed this endpoint; the latest version is shown. Try again if you still want to."
            : toggle.error.message}
        </p>
      )}
    </div>
  );
}
