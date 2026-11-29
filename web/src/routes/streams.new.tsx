import { useMutation, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { type CreateChannel, unwrap } from "@/api/client";
import { useApiClient } from "@/api/context";
import { monitoringKeys, useAuthProfilesAll, useCan, useProbeProfiles } from "@/api/monitoring";
import { createFailureErrors } from "@/api/stream-save";
import { Crumb, PageHeader } from "@/components/page-header";
import { EndpointTest } from "@/components/probe-test";
import { StreamForm } from "@/components/stream-form";
import { buttonVariants } from "@/components/ui/button";
import { type FormErrors, hasErrors } from "@/lib/form-errors";
import { emptyStream, toCreateChannel, validateStream } from "@/lib/stream-draft";
import { useFocusRequest } from "@/lib/use-focus-request";

export const Route = createFileRoute("/streams/new")({
  component: AddStream,
});

/**
 * Add a stream: one form, one request. The channel and its endpoints are created together or
 * not at all, then the stream's page opens. Each endpoint can be tested through an agent
 * first, before anything is saved.
 */
function AddStream() {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const probeProfiles = useProbeProfiles();
  const canReadProfiles = useCan("auth_profiles:read");
  const canTest = useCan("probe_tests:run");
  const authProfiles = useAuthProfilesAll(canReadProfiles);
  // Without the permission (or when they fail to load) the only choice is no profile.
  const profileOptions = canReadProfiles ? authProfiles.data : [];
  const defaultProbe = probeProfiles.data?.find((p) => p.kind === "standard")?.id ?? "";

  const [draft, setDraft] = useState(() => emptyStream(""));
  const [errors, setErrors] = useState<FormErrors>({});
  const [summaryRef, focusSummary] = useFocusRequest<HTMLDivElement>();

  // Start endpoints on the standard profile once it is known, unless one was already picked.
  useEffect(() => {
    if (defaultProbe !== "") {
      setDraft((current) => ({
        ...current,
        endpoints: current.endpoints.map((e) =>
          e.probeProfileId === "" ? { ...e, probeProfileId: defaultProbe } : e,
        ),
      }));
    }
  }, [defaultProbe]);

  const create = useMutation({
    mutationFn: async (body: CreateChannel) => unwrap(await api.POST("/api/v1/channels", { body })),
  });

  const submit = () => {
    const found = validateStream(draft);
    setErrors(found);
    if (hasErrors(found)) {
      focusSummary();
      return;
    }
    create.mutate(toCreateChannel(draft), {
      onSuccess: async (channel) => {
        queryClient.setQueryData(monitoringKeys.channel(channel.id), channel);
        await Promise.all([
          queryClient.invalidateQueries({ queryKey: monitoringKeys.channels }),
          queryClient.invalidateQueries({ queryKey: monitoringKeys.endpoints }),
        ]);
        await navigate({ to: "/streams/$id", params: { id: channel.id } });
      },
      onError: (error) => {
        setErrors(createFailureErrors(error, draft));
        focusSummary();
      },
    });
  };

  return (
    <div className="flex max-w-3xl flex-col gap-6">
      <PageHeader
        title="Add stream"
        description="Name the stream and give the URL of each place it is watched at."
        breadcrumb={
          <Crumb>
            <Link to="/">Overview</Link>
          </Crumb>
        }
      />
      <StreamForm
        draft={draft}
        onChange={setDraft}
        errors={errors}
        summaryRef={summaryRef}
        onSubmit={submit}
        submitting={create.isPending}
        submitLabel="Add stream"
        cancel={
          <Link to="/" className={buttonVariants({ variant: "ghost" })}>
            Cancel
          </Link>
        }
        authProfiles={profileOptions}
        authProfilesRead={canReadProfiles ? authProfiles : undefined}
        probeProfiles={probeProfiles.data}
        defaultProbeProfileId={defaultProbe}
        {...(canTest
          ? {
              endpointFooter: (endpoint, position) => (
                <EndpointTest
                  url={endpoint.url}
                  authProfileId={endpoint.authProfileId}
                  position={position}
                />
              ),
            }
          : {})}
      />
    </div>
  );
}
