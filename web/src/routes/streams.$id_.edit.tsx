import { useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useRef, useState } from "react";
import { ApiError, type Channel, type Endpoint } from "@/api/client";
import { useApiClient } from "@/api/context";
import {
  channelEndpointsQuery,
  channelQuery,
  monitoringKeys,
  useAuthProfilesAll,
  useCan,
  useProbeProfiles,
} from "@/api/monitoring";
import { saveFailureView, saveStream } from "@/api/stream-save";
import { ConflictNotice, EDITS_KEPT, MergedNotice } from "@/components/conflict-notice";
import { ErrorPanel } from "@/components/error-panel";
import { Crumb, PageHeader } from "@/components/page-header";
import { StreamForm } from "@/components/stream-form";
import { StreamGone } from "@/components/stream-gone";
import { buttonVariants } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { addError, FORM, type FormErrors, hasErrors } from "@/lib/form-errors";
import {
  draftFromSaved,
  mergeAfterConflict,
  planStreamSave,
  type SaveState,
  streamEditsMadeWhileSaving,
  validateStream,
} from "@/lib/stream-draft";
import { useFocusRequest } from "@/lib/use-focus-request";

export const Route = createFileRoute("/streams/$id_/edit")({
  component: EditStream,
});

function EditStream() {
  const { id } = Route.useParams();
  const api = useApiClient();
  const channel = useQuery(channelQuery(api, id));
  const endpoints = useQuery(channelEndpointsQuery(api, id));

  if (channel.isPending || endpoints.isPending) {
    return <Skeleton className="h-96 w-full max-w-3xl" />;
  }
  if (channel.isError && channel.error instanceof ApiError && channel.error.status === 404) {
    return <StreamGone />;
  }
  // Only a first read that fails takes the page. The form copies what was read once, so a
  // failed re-read (a focus, a failover) changes nothing it shows; replacing it would throw
  // away what the operator typed.
  if (channel.data === undefined || endpoints.data === undefined) {
    return (
      <ErrorPanel
        title="Could not load this stream"
        error={channel.error ?? endpoints.error}
        onRetry={() => {
          void channel.refetch();
          void endpoints.refetch();
        }}
      />
    );
  }
  // Keyed by stream: the form copies what was read once and is never reset by a refetch, so
  // a background refresh cannot wipe what the operator is typing.
  return <EditStreamForm key={id} channel={channel.data} endpoints={endpoints.data} />;
}

function freshState(channel: Channel, endpoints: readonly Endpoint[]): SaveState {
  return {
    base: draftFromSaved(channel, endpoints),
    channelVersion: channel.version,
    draft: draftFromSaved(channel, endpoints),
  };
}

function EditStreamForm({
  channel,
  endpoints,
}: {
  channel: Channel;
  endpoints: readonly Endpoint[];
}) {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const probeProfiles = useProbeProfiles();
  const canReadProfiles = useCan("auth_profiles:read");
  const authProfiles = useAuthProfilesAll(canReadProfiles);
  const profileOptions = canReadProfiles ? authProfiles.data : [];
  const defaultProbe = probeProfiles.data?.find((p) => p.kind === "standard")?.id ?? "";

  const [state, setState] = useState(() => freshState(channel, endpoints));
  const [errors, setErrors] = useState<FormErrors>({});
  const [conflict, setConflict] = useState(false);
  const [notes, setNotes] = useState<string[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [gone, setGone] = useState(false);
  /** A save came back after the operator typed more, which is kept as unsaved changes. */
  const [kept, setKept] = useState(false);
  // The draft as it is now, for a save that comes back after the operator typed more.
  const stateNow = useRef(state);
  stateNow.current = state;
  const [summaryRef, focusSummary] = useFocusRequest<HTMLDivElement>();
  const [conflictRef, focusConflict] = useFocusRequest<HTMLDivElement>();
  const [notesRef, focusNotes] = useFocusRequest<HTMLDivElement>();

  const refresh = () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: monitoringKeys.channels }),
      queryClient.invalidateQueries({ queryKey: monitoringKeys.endpoints }),
    ]);

  const submit = async () => {
    const found = validateStream(state.draft);
    setErrors(found);
    setNotes(null);
    setKept(false);
    if (hasErrors(found)) {
      focusSummary();
      return;
    }
    const ops = planStreamSave(channel.id, state.base, state.channelVersion, state.draft);
    if (ops.length > 0) {
      setBusy(true);
      const sent = state.draft;
      const outcome = await saveStream(api, channel.id, ops, state);
      setBusy(false);
      // What was typed while it saved is kept, on top of what the save recorded.
      const typed = streamEditsMadeWhileSaving(outcome.state, sent, stateNow.current.draft);
      setState(typed ?? outcome.state);
      await refresh();
      if (outcome.kind === "failed") {
        const view = saveFailureView(outcome.op, outcome.error);
        setErrors(view.errors);
        setConflict(view.conflict);
        if (view.conflict) focusConflict();
        else focusSummary();
        return;
      }
      // Saved, but not all of it: stay, with the rest as unsaved changes. Focus stays where
      // the operator is typing; the notice is a status, read out without moving it.
      if (typed !== null) {
        setKept(true);
        return;
      }
    }
    await navigate({ to: "/streams/$id", params: { id: channel.id } });
  };

  /** Reads the stream as it is now, bypassing the cache. */
  const readLatest = async () => {
    const [latestChannel, latestEndpoints] = await Promise.all([
      queryClient.fetchQuery({ ...channelQuery(api, channel.id), staleTime: 0 }),
      queryClient.fetchQuery({ ...channelEndpointsQuery(api, channel.id), staleTime: 0 }),
    ]);
    return { channel: latestChannel, endpoints: latestEndpoints };
  };

  const reload = async (keepEdits: boolean) => {
    setBusy(true);
    try {
      const latest = await readLatest();
      if (keepEdits) {
        const merged = mergeAfterConflict(state.base, state.draft, latest);
        setState({ base: merged.base, channelVersion: merged.channelVersion, draft: merged.draft });
        setNotes(merged.notes);
        focusNotes();
      } else {
        setState(freshState(latest.channel, latest.endpoints));
        setNotes(null);
      }
      setConflict(false);
      setErrors({});
    } catch (error) {
      if (error instanceof ApiError && error.status === 404) {
        setGone(true);
      } else {
        setErrors(addError({}, FORM, error instanceof Error ? error.message : String(error)));
        focusSummary();
      }
    } finally {
      setBusy(false);
    }
  };

  if (gone) {
    return <StreamGone />;
  }

  return (
    <div className="flex max-w-3xl flex-col gap-6">
      <PageHeader
        title={`Edit ${channel.name}`}
        breadcrumb={
          <>
            <Crumb>
              <Link to="/">Overview</Link>
            </Crumb>
            <Crumb>
              <Link to="/streams/$id" params={{ id: channel.id }}>
                {channel.name}
              </Link>
            </Crumb>
          </>
        }
      />
      <StreamForm
        draft={state.draft}
        onChange={(draft) => setState((current) => ({ ...current, draft }))}
        errors={errors}
        summaryRef={summaryRef}
        onSubmit={() => void submit()}
        submitting={busy}
        submitLabel="Save changes"
        banner={
          conflict ? (
            <ConflictNotice
              ref={conflictRef}
              busy={busy}
              onKeepEdits={() => void reload(true)}
              onDiscardEdits={() => void reload(false)}
            />
          ) : notes !== null ? (
            <MergedNotice ref={notesRef} notes={notes} />
          ) : kept ? (
            <p
              role="status"
              className="rounded-md border border-line border-l-4 border-l-accent bg-surface-raised px-4 py-3 text-sm font-medium"
            >
              {EDITS_KEPT}
            </p>
          ) : undefined
        }
        cancel={
          <Link
            to="/streams/$id"
            params={{ id: channel.id }}
            className={buttonVariants({ variant: "ghost" })}
          >
            Cancel
          </Link>
        }
        authProfiles={profileOptions}
        authProfilesRead={canReadProfiles ? authProfiles : undefined}
        probeProfiles={probeProfiles.data}
        defaultProbeProfileId={defaultProbe}
      />
    </div>
  );
}
