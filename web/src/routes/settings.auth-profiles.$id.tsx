import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { Trash2 } from "lucide-react";
import { useRef, useState } from "react";
import { authProfileFailure } from "@/api/auth-profile-save";
import { ApiError, type AuthProfile, type UpdateAuthProfile, unwrap } from "@/api/client";
import { useApiClient } from "@/api/context";
import { authProfileQuery, monitoringKeys, profileEndpointsQuery, useCan } from "@/api/monitoring";
import { useVersionedDelete } from "@/api/versioned-delete";
import { AuthProfileForm } from "@/components/auth-profile-form";
import { ConfirmDialog } from "@/components/confirm-dialog";
import { ConflictNotice, EDITS_KEPT, MergedNotice } from "@/components/conflict-notice";
import { ErrorPanel } from "@/components/error-panel";
import { Crumb, PageHeader } from "@/components/page-header";
import { ReadFailed } from "@/components/read-failed";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import {
  type AuthProfileDraft,
  authProfileEditsMadeWhileSaving,
  draftFromProfile,
  mergeAuthProfileAfterConflict,
  toUpdateAuthProfile,
  validateAuthProfile,
} from "@/lib/auth-profile-draft";
import { type FormErrors, hasErrors } from "@/lib/form-errors";
import { useFocusRequest } from "@/lib/use-focus-request";

export const Route = createFileRoute("/settings/auth-profiles/$id")({
  component: AuthProfilePage,
});

function AuthProfilePage() {
  const { id } = Route.useParams();
  const api = useApiClient();
  const profile = useQuery(authProfileQuery(api, id));

  if (profile.isPending) {
    return <Skeleton className="h-96 w-full max-w-3xl" />;
  }
  if (profile.isError && profile.error instanceof ApiError && profile.error.status === 404) {
    return <ProfileGone />;
  }
  // Only a first read that fails takes the page: after a good one, a failed re-read keeps the
  // form and what is typed in it.
  if (profile.data === undefined) {
    return (
      <ErrorPanel
        title="Could not load this auth profile"
        error={profile.error}
        onRetry={() => void profile.refetch()}
      />
    );
  }
  // Keyed by profile: the form copies what was read once, so a background refetch never
  // resets what the operator is typing.
  return (
    <div className="flex max-w-3xl flex-col gap-6">
      {profile.isRefetchError && (
        <ReadFailed
          subject="This auth profile"
          shown="The profile below is"
          error={profile.error}
          readAt={profile.dataUpdatedAt}
        />
      )}
      <EditAuthProfile key={id} profile={profile.data} />
      <UsedBy profileId={id} />
    </div>
  );
}

function ProfileGone() {
  return (
    <div className="flex flex-col items-start gap-2">
      <h2 className="text-xl font-bold tracking-tight">Auth profile not found</h2>
      <p className="text-muted">It may have been deleted.</p>
      <Link
        to="/settings/auth-profiles"
        className="font-medium text-accent underline underline-offset-4"
      >
        Go to the auth profiles
      </Link>
    </div>
  );
}

function credentialFrom(profile: AuthProfile): AuthProfileDraft["credential"] {
  return draftFromProfile(profile).credential;
}

function EditAuthProfile({ profile }: { profile: AuthProfile }) {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const canWrite = useCan("auth_profiles:write");
  const [base, setBase] = useState(profile);
  const [draft, setDraft] = useState(() => draftFromProfile(profile));
  const [errors, setErrors] = useState<FormErrors>({});
  const [conflict, setConflict] = useState(false);
  const [notice, setNotice] = useState<"saved" | "kept" | "unchanged" | "merged" | null>(null);
  // The draft as it is now, for a save that comes back after the operator typed more.
  const draftNow = useRef(draft);
  draftNow.current = draft;
  const [busy, setBusy] = useState(false);
  const [summaryRef, focusSummary] = useFocusRequest<HTMLDivElement>();
  const [conflictRef, focusConflict] = useFocusRequest<HTMLDivElement>();
  const [noticeRef, focusNotice] = useFocusRequest<HTMLDivElement>();

  const update = useMutation({
    mutationFn: async (body: UpdateAuthProfile) =>
      unwrap(
        await api.PATCH("/api/v1/auth-profiles/{id}", {
          params: { path: { id: profile.id } },
          body,
        }),
      ),
    // A replaced credential's values are in the request body: do not keep them around.
    gcTime: 0,
  });

  /** Shows what the server now holds; typed secret values are dropped with the old draft. */
  const settle = (stored: AuthProfile) => {
    setBase(stored);
    setDraft(draftFromProfile(stored));
    queryClient.setQueryData(monitoringKeys.authProfile(stored.id), stored);
  };

  const submit = () => {
    const found = validateAuthProfile(draft);
    setErrors(found);
    setNotice(null);
    if (hasErrors(found)) {
      focusSummary();
      return;
    }
    const body = toUpdateAuthProfile(base, draft);
    if (body === null) {
      setNotice("unchanged");
      focusNotice();
      return;
    }
    const sent = draft;
    update.mutate(body, {
      onSuccess: async (stored) => {
        update.reset();
        const kept = authProfileEditsMadeWhileSaving(sent, draftNow.current, stored);
        if (kept === null) {
          settle(stored);
          setNotice("saved");
          focusNotice();
        } else {
          // What was typed while it saved stays, as unsaved changes. Focus stays where the
          // operator is typing; the notice is a status, read out without moving it.
          setBase(stored);
          setDraft(kept);
          queryClient.setQueryData(monitoringKeys.authProfile(stored.id), stored);
          setNotice("kept");
        }
        await queryClient.invalidateQueries({ queryKey: monitoringKeys.authProfiles });
      },
      onError: (error) => {
        update.reset();
        const failure = authProfileFailure(error, draft, { creating: false });
        setErrors(failure.errors);
        setConflict(failure.conflict);
        if (failure.conflict) focusConflict();
        else focusSummary();
      },
    });
  };

  const reload = async (keepEdits: boolean) => {
    setBusy(true);
    try {
      const latest = await queryClient.fetchQuery({
        ...authProfileQuery(api, profile.id),
        staleTime: 0,
      });
      if (keepEdits) {
        setDraft(mergeAuthProfileAfterConflict(base, draft, latest));
        setBase(latest);
        setNotice("merged");
        focusNotice();
      } else {
        settle(latest);
      }
      setConflict(false);
      setErrors({});
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-6">
      <PageHeader
        level="h2"
        title={base.name}
        breadcrumb={
          <Crumb>
            <Link to="/settings/auth-profiles">Auth profiles</Link>
          </Crumb>
        }
        actions={canWrite ? <DeleteAuthProfile profile={base} /> : undefined}
      />
      {notice === "saved" || notice === "kept" || notice === "unchanged" ? (
        <div
          ref={noticeRef}
          role="status"
          tabIndex={-1}
          className="rounded-md border border-line border-l-4 border-l-accent bg-surface-raised px-4 py-3 text-sm font-medium"
        >
          {notice === "saved"
            ? "Saved."
            : notice === "kept"
              ? EDITS_KEPT
              : "Nothing changed, so nothing was saved."}
        </div>
      ) : null}
      <AuthProfileForm
        draft={draft}
        onChange={setDraft}
        errors={errors}
        summaryRef={summaryRef}
        onSubmit={submit}
        submitting={update.isPending || busy}
        submitLabel="Save changes"
        stored={base.credential}
        onReplaceCredential={() =>
          setDraft((current) => ({
            ...current,
            replaceCredential: true,
            credential: credentialFrom(base),
          }))
        }
        onKeepCredential={() =>
          setDraft((current) => ({
            ...current,
            replaceCredential: false,
            credential: credentialFrom(base),
          }))
        }
        banner={
          conflict ? (
            <ConflictNotice
              ref={conflictRef}
              busy={busy}
              onKeepEdits={() => void reload(true)}
              onDiscardEdits={() => void reload(false)}
            />
          ) : notice === "merged" ? (
            <MergedNotice ref={noticeRef} notes={[]} />
          ) : undefined
        }
        cancel={
          <Link to="/settings/auth-profiles" className={buttonVariants({ variant: "ghost" })}>
            Back to auth profiles
          </Link>
        }
      />
    </div>
  );
}

function DeleteAuthProfile({ profile }: { profile: AuthProfile }) {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [open, setOpen] = useState(false);
  // `profile` is what the form read, kept while the operator edits; after a conflict the hook
  // reads the latest itself instead of resending that version.
  const remove = useVersionedDelete({
    shown: profile,
    readLatest: () =>
      queryClient.fetchQuery({ ...authProfileQuery(api, profile.id), staleTime: 0 }),
    remove: async (version) =>
      unwrap(
        await api.DELETE("/api/v1/auth-profiles/{id}", {
          params: { path: { id: profile.id }, query: { version } },
        }),
      ),
    onDeleted: async () => {
      queryClient.removeQueries({ queryKey: monitoringKeys.authProfile(profile.id) });
      await queryClient.invalidateQueries({ queryKey: monitoringKeys.authProfiles });
      await navigate({ to: "/settings/auth-profiles" });
    },
    onFailed: (error) => {
      // In use: refresh the endpoints that block it, which the page lists.
      if (error instanceof ApiError && error.code === "conflict") {
        void queryClient.invalidateQueries({
          queryKey: monitoringKeys.profileEndpoints(profile.id),
        });
      }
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
        description="Its stored credential is erased. A profile in use by an endpoint cannot be deleted."
        confirmLabel={remove.conflict ? "Delete anyway" : "Delete auth profile"}
        busy={remove.deleting || remove.reading}
        busyLabel={remove.reading ? "Loading the latest version" : "Deleting"}
        onConfirm={remove.confirm}
        error={
          remove.error === null ? undefined : (
            <p role="alert" className="text-sm text-danger">
              {!remove.conflict
                ? remove.error.message
                : remove.reading
                  ? "Someone changed this profile after you opened it. Loading the latest version."
                  : "Someone changed this profile after you opened it. The latest version is loaded; delete again to remove it anyway."}
            </p>
          )
        }
      />
    </>
  );
}

/** The endpoints that send this profile's credential; they block a delete. */
function UsedBy({ profileId }: { profileId: string }) {
  const api = useApiClient();
  const canReadChannels = useCan("channels:read");
  const users = useQuery({ ...profileEndpointsQuery(api, profileId), enabled: canReadChannels });
  if (!canReadChannels) {
    return null;
  }
  return (
    <Card aria-labelledby="used-by-heading">
      <CardHeader>
        <CardTitle id="used-by-heading">Used by</CardTitle>
        <CardDescription>Endpoints that send this credential.</CardDescription>
      </CardHeader>
      <CardContent>
        {users.isRefetchError && (
          <div className="pb-3">
            <ReadFailed
              subject="The endpoints using it"
              shown="The list is"
              error={users.error}
              readAt={users.dataUpdatedAt}
            />
          </div>
        )}
        {users.isPending ? (
          <Skeleton className="h-6 w-48" />
        ) : users.data === undefined ? (
          <ErrorPanel
            title="Could not load the endpoints"
            error={users.error}
            onRetry={() => void users.refetch()}
          />
        ) : users.data.items.length === 0 ? (
          <p className="text-sm text-muted">No endpoint uses this profile.</p>
        ) : (
          <ul className="flex flex-col gap-1.5 text-sm">
            {users.data.items.map((endpoint) => (
              <li key={endpoint.id} className="flex flex-wrap items-baseline gap-x-2">
                <Link
                  to="/streams/$id"
                  params={{ id: endpoint.channel_id }}
                  className="font-medium text-accent underline-offset-4 hover:underline"
                >
                  {endpoint.name}
                </Link>
                <span className="font-mono text-xs break-all text-muted">
                  {hostOf(endpoint.source.url)}
                </span>
              </li>
            ))}
            {users.data.next_cursor !== null && users.data.next_cursor !== undefined && (
              <li className="text-muted">And more.</li>
            )}
          </ul>
        )}
      </CardContent>
    </Card>
  );
}

function hostOf(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}
