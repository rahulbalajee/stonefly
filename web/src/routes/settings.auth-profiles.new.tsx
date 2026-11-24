import { useMutation, useQueryClient } from "@tanstack/react-query";
import { createFileRoute, Link, useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { authProfileFailure } from "@/api/auth-profile-save";
import { type CreateAuthProfile, unwrap } from "@/api/client";
import { useApiClient } from "@/api/context";
import { monitoringKeys } from "@/api/monitoring";
import { AuthProfileForm } from "@/components/auth-profile-form";
import { Crumb, PageHeader } from "@/components/page-header";
import { buttonVariants } from "@/components/ui/button";
import {
  emptyAuthProfile,
  toCreateAuthProfile,
  validateAuthProfile,
} from "@/lib/auth-profile-draft";
import { type FormErrors, hasErrors } from "@/lib/form-errors";
import { useFocusRequest } from "@/lib/use-focus-request";

export const Route = createFileRoute("/settings/auth-profiles/new")({
  component: AddAuthProfile,
});

function AddAuthProfile() {
  const api = useApiClient();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [draft, setDraft] = useState(emptyAuthProfile);
  const [errors, setErrors] = useState<FormErrors>({});
  const [summaryRef, focusSummary] = useFocusRequest<HTMLDivElement>();

  const create = useMutation({
    mutationFn: async (body: CreateAuthProfile) =>
      unwrap(await api.POST("/api/v1/auth-profiles", { body })),
    // The request body holds the secret values: drop it from the mutation cache as soon as this
    // page is gone, instead of keeping it in memory for the default five minutes.
    gcTime: 0,
  });

  const submit = () => {
    const found = validateAuthProfile(draft);
    setErrors(found);
    if (hasErrors(found)) {
      focusSummary();
      return;
    }
    create.mutate(toCreateAuthProfile(draft), {
      onSuccess: async (profile) => {
        queryClient.setQueryData(monitoringKeys.authProfile(profile.id), profile);
        await queryClient.invalidateQueries({ queryKey: monitoringKeys.authProfiles });
        await navigate({ to: "/settings/auth-profiles/$id", params: { id: profile.id } });
      },
      onError: (error) => {
        setErrors(authProfileFailure(error, draft, { creating: true }).errors);
        focusSummary();
      },
    });
  };

  return (
    <div className="flex max-w-3xl flex-col gap-6">
      <PageHeader
        level="h2"
        title="Add auth profile"
        breadcrumb={
          <Crumb>
            <Link to="/settings/auth-profiles">Auth profiles</Link>
          </Crumb>
        }
      />
      <AuthProfileForm
        draft={draft}
        onChange={setDraft}
        errors={errors}
        summaryRef={summaryRef}
        onSubmit={submit}
        submitting={create.isPending}
        submitLabel="Add auth profile"
        cancel={
          <Link to="/settings/auth-profiles" className={buttonVariants({ variant: "ghost" })}>
            Cancel
          </Link>
        }
      />
    </div>
  );
}
