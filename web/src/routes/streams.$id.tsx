import { useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { Pencil, Trash2 } from "lucide-react";
import { useState } from "react";
import { ApiError, type Channel, type Endpoint, unwrap } from "@/api/client";
import { useApiClient } from "@/api/context";
import {
  channelEndpointsQuery,
  channelQuery,
  monitoringKeys,
  useAuthProfilesAll,
  useCan,
  useProbeProfiles,
} from "@/api/monitoring";
import { useVersionedDelete } from "@/api/versioned-delete";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { ErrorPanel } from "@/components/error-panel";
import { LabelChips } from "@/components/label-chips";
import { Crumb, PageHeader } from "@/components/page-header";
import { StreamGone } from "@/components/stream-gone";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { formatDateTime } from "@/lib/format";

export const Route = createFileRoute("/streams/$id")({
  component: StreamDetail,
});

/**
 * One stream: its configuration and the endpoints it is watched at. PR 1.6b adds the status,
 * the checks behind it, the strips, charts and request log above the endpoints, and a status
 * column to the endpoint table.
 */
function StreamDetail() {
  const { id } = Route.useParams();
  const api = useApiClient();
  const channel = useQuery(channelQuery(api, id));
  const endpoints = useQuery(channelEndpointsQuery(api, id));

  if (channel.isPending) {
    return (
      <div className="flex flex-col gap-4">
        <Skeleton className="h-10 w-72" />
        <Skeleton className="h-40 w-full" />
      </div>
    );
  }
  if (channel.isError) {
    return channel.error instanceof ApiError && channel.error.status === 404 ? (
      <StreamGone />
    ) : (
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
      <Card aria-labelledby="endpoints-heading">
        <CardHeader className="pb-3">
          <CardTitle id="endpoints-heading">Endpoints</CardTitle>
          <CardDescription>The URLs this stream is watched at.</CardDescription>
        </CardHeader>
        {endpoints.isPending ? (
          <div className="p-5">
            <Skeleton className="h-16 w-full" />
          </div>
        ) : endpoints.isError ? (
          <div className="p-5">
            <ErrorPanel
              title="Could not load the endpoints"
              error={endpoints.error}
              onRetry={() => void endpoints.refetch()}
            />
          </div>
        ) : endpoints.data.length === 0 ? (
          <p className="px-5 pb-5 text-sm text-muted">This stream has no endpoints yet.</p>
        ) : (
          <EndpointTable endpoints={endpoints.data} />
        )}
      </Card>
      <p className="text-sm text-muted">
        Last changed{" "}
        <time dateTime={channel.data.updated_at}>{formatDateTime(channel.data.updated_at)}</time>
      </p>
    </div>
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

function EndpointTable({ endpoints }: { endpoints: readonly Endpoint[] }) {
  const canReadProfiles = useCan("auth_profiles:read");
  const authProfiles = useAuthProfilesAll(canReadProfiles);
  const probeProfiles = useProbeProfiles();
  const profileName = (id: string | null | undefined) => {
    if (id === null || id === undefined) return "None";
    return authProfiles.data?.find((p) => p.id === id)?.name ?? "Set";
  };
  const probeName = (id: string) => probeProfiles.data?.find((p) => p.id === id)?.name ?? "";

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
          {endpoints.map((endpoint) => (
            <tr key={endpoint.id} className="border-b border-line last:border-b-0">
              <th scope="row" className="px-5 py-3 align-top font-medium">
                {endpoint.name}
                {Object.keys(endpoint.labels).length > 0 && (
                  <LabelChips labels={endpoint.labels} className="mt-1.5 font-normal" />
                )}
              </th>
              <td className="max-w-md px-5 py-3 align-top font-mono text-xs break-all">
                {endpoint.source.url}
              </td>
              <td className="px-5 py-3 align-top">{profileName(endpoint.auth_profile_id)}</td>
              <td className="px-5 py-3 align-top capitalize">
                {probeName(endpoint.probe_profile_id)}
              </td>
              <td className="px-5 py-3 align-top">{endpoint.enabled ? "On" : "Paused"}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
