import { Plus, RotateCw, Trash2 } from "lucide-react";
import type { ReactNode, Ref } from "react";
import { flushSync } from "react-dom";
import type { AuthProfile, ProbeProfile } from "@/api/client";
import { errorsFor, type FormErrors, hasErrorsUnder } from "@/lib/form-errors";
import {
  type EndpointDraft,
  type EndpointField,
  endpointPath,
  newEndpoint,
  type StreamDraft,
} from "@/lib/stream-draft";
import { ErrorPanel } from "./error-panel";
import { ErrorSummary } from "./error-summary";
import { PairsEditor } from "./pairs-editor";
import { ReadFailed } from "./read-failed";
import { Button } from "./ui/button";
import { controlProps, Field, FieldErrors, fieldId } from "./ui/field";
import { Checkbox, Input, Select } from "./ui/input";

const ENDPOINT_FIELD_WORDS: Record<EndpointField, string> = {
  name: "name",
  url: "URL",
  labels: "labels",
  authProfileId: "auth profile",
  probeProfileId: "probe profile",
};

/** How the error summary names a path of this form. */
export function describeStreamPath(draft: StreamDraft, path: string): string {
  if (path === "name") return "Stream name";
  if (path === "labels") return "Labels";
  if (path === "endpoints") return "Endpoints";
  const index = draft.endpoints.findIndex(
    (e) => path === endpointPath(e.key) || path.startsWith(`${endpointPath(e.key)}.`),
  );
  const endpoint = draft.endpoints[index];
  if (endpoint === undefined) return path;
  const field = path.slice(endpointPath(endpoint.key).length + 1) as EndpointField | "";
  return field === ""
    ? `Endpoint ${index + 1}`
    : `Endpoint ${index + 1} ${ENDPOINT_FIELD_WORDS[field]}`;
}

function titleCase(word: string): string {
  return word.charAt(0).toUpperCase() + word.slice(1);
}

interface StreamFormProps {
  draft: StreamDraft;
  onChange: (draft: StreamDraft) => void;
  errors: FormErrors;
  summaryRef: Ref<HTMLDivElement>;
  onSubmit: () => void;
  submitting: boolean;
  submitLabel: string;
  /** Leaves the form; a link back to where the operator came from. */
  cancel: ReactNode;
  /** Shown above the fields, for a version conflict. */
  banner?: ReactNode;
  /** Undefined while loading or when never read; empty when there are none to choose. */
  authProfiles: readonly AuthProfile[] | undefined;
  /**
   * The read of the auth profiles, when the operator may read them: a failed one is said
   * above the endpoints with a retry, and a failed re-read keeps the last read's choices.
   */
  authProfilesRead?: AuthProfilesRead | undefined;
  probeProfiles: readonly ProbeProfile[] | undefined;
  /** The probe profile a new endpoint starts with. */
  defaultProbeProfileId: string;
  /** Shown at the foot of each endpoint's group: the Test button and its result. */
  endpointFooter?: (endpoint: EndpointDraft, position: number) => ReactNode;
}

/** What the form needs of the auth profiles' query. */
export interface AuthProfilesRead {
  isError: boolean;
  data: readonly AuthProfile[] | undefined;
  error: unknown;
  dataUpdatedAt: number;
  refetch: () => unknown;
}

/** A failed read of the auth profiles, said once above the endpoints, with a retry. */
function AuthProfilesUnread({ read }: { read: AuthProfilesRead }) {
  if (!read.isError) return null;
  if (read.data === undefined) {
    return (
      <ErrorPanel
        title="Could not load the auth profiles"
        error={read.error}
        onRetry={() => void read.refetch()}
      />
    );
  }
  return (
    <div className="flex flex-col items-start gap-2">
      <ReadFailed
        subject="The auth profiles"
        shown="The choices are"
        error={read.error}
        readAt={read.dataUpdatedAt}
      />
      <Button size="sm" onClick={() => void read.refetch()}>
        <RotateCw aria-hidden="true" />
        Read the auth profiles again
      </Button>
    </div>
  );
}

/**
 * The one form that adds or edits a stream: its name and labels, and the endpoints it is
 * watched at. Adding needs a name and a URL; everything else has a default.
 */
export function StreamForm({
  draft,
  onChange,
  errors,
  summaryRef,
  onSubmit,
  submitting,
  submitLabel,
  cancel,
  banner,
  authProfiles,
  authProfilesRead,
  probeProfiles,
  defaultProbeProfileId,
  endpointFooter,
}: StreamFormProps) {
  const profilesUnread = authProfilesRead?.isError === true && authProfilesRead.data === undefined;
  const setEndpoint = (next: EndpointDraft) =>
    onChange({
      ...draft,
      endpoints: draft.endpoints.map((e) => (e.key === next.key ? next : e)),
    });

  const addEndpoint = () => {
    const endpoint = newEndpoint(defaultProbeProfileId);
    // Render the new endpoint now, so focus moves to its first field before the next key
    // press: a deferred focus could land while the operator is already typing elsewhere.
    flushSync(() => onChange({ ...draft, endpoints: [...draft.endpoints, endpoint] }));
    document.getElementById(fieldId(endpointPath(endpoint.key, "name")))?.focus();
  };

  const removeEndpoint = (key: string) => {
    onChange({ ...draft, endpoints: draft.endpoints.filter((e) => e.key !== key) });
    document.getElementById("add-endpoint")?.focus();
  };

  return (
    <form
      noValidate
      aria-label={submitLabel}
      className="flex flex-col gap-6"
      onSubmit={(event) => {
        event.preventDefault();
        onSubmit();
      }}
    >
      <ErrorSummary
        ref={summaryRef}
        errors={errors}
        labelFor={(path) => describeStreamPath(draft, path)}
      />
      {banner}

      <section className="flex flex-col gap-5 rounded-lg border border-line bg-surface p-5 shadow-card">
        <Field
          path="name"
          label="Stream name"
          description="How operators know this stream, for example Example Sports 1."
          errors={errorsFor(errors, "name")}
          required
        >
          {(control) => (
            <Input
              {...control}
              value={draft.name}
              autoComplete="off"
              onChange={(event) => onChange({ ...draft, name: event.target.value })}
            />
          )}
        </Field>
        <PairsEditor
          path="labels"
          legend="Labels"
          description="Optional. Filter and group streams by them, for example customer or tier."
          rows={draft.labels}
          onChange={(labels) => onChange({ ...draft, labels })}
          noun="Label"
          nameLabel="Key"
          valueLabel="Value"
          namePlaceholder="tier"
          valuePlaceholder="premium"
          errors={errorsFor(errors, "labels")}
        />
      </section>

      <section aria-labelledby="endpoints-heading" className="flex flex-col gap-4">
        <div>
          <h2 id="endpoints-heading" className="text-xl font-bold tracking-tight">
            Endpoints
          </h2>
          <p className="text-sm text-muted">
            The URLs this stream is watched at, such as the origin and each CDN.
          </p>
        </div>
        <div id={fieldId("endpoints")} tabIndex={-1}>
          <FieldErrors id={fieldId("endpoints")} errors={errorsFor(errors, "endpoints")} />
        </div>
        {authProfilesRead !== undefined && <AuthProfilesUnread read={authProfilesRead} />}
        {draft.endpoints.map((endpoint, index) => (
          <EndpointFieldset
            key={endpoint.key}
            endpoint={endpoint}
            position={index + 1}
            errors={errors}
            onChange={setEndpoint}
            onRemove={draft.endpoints.length > 1 ? () => removeEndpoint(endpoint.key) : undefined}
            authProfiles={authProfiles}
            profilesUnread={profilesUnread}
            probeProfiles={probeProfiles}
            footer={endpointFooter?.(endpoint, index + 1)}
          />
        ))}
        <div>
          <Button id="add-endpoint" onClick={addEndpoint}>
            <Plus aria-hidden="true" />
            Add endpoint
          </Button>
        </div>
      </section>

      <div className="flex flex-wrap items-center gap-3 border-t border-line pt-5">
        <Button type="submit" variant="primary" disabled={submitting}>
          {submitting ? "Saving" : submitLabel}
        </Button>
        {cancel}
      </div>
    </form>
  );
}

interface EndpointFieldsetProps {
  endpoint: EndpointDraft;
  position: number;
  errors: FormErrors;
  onChange: (endpoint: EndpointDraft) => void;
  /** Undefined when this is the only endpoint, which cannot be removed. */
  onRemove: (() => void) | undefined;
  authProfiles: readonly AuthProfile[] | undefined;
  /** The auth profiles could not be read at all, so a chosen one cannot be named. */
  profilesUnread: boolean;
  probeProfiles: readonly ProbeProfile[] | undefined;
  /** At the foot of the group; it lives as long as the group, keyed by `endpoint.key`. */
  footer: ReactNode;
}

/** One endpoint of the form, with its Test button and result at its foot. */
function EndpointFieldset({
  endpoint,
  position,
  errors,
  onChange,
  onRemove,
  authProfiles,
  profilesUnread,
  probeProfiles,
  footer,
}: EndpointFieldsetProps) {
  const path = (field: EndpointField) => endpointPath(endpoint.key, field);
  const groupId = fieldId(endpointPath(endpoint.key));
  const groupErrors = errorsFor(errors, endpointPath(endpoint.key));
  const selectedProfile = authProfiles?.find((p) => p.id === endpoint.authProfileId);
  const selectedProbe = probeProfiles?.find((p) => p.id === endpoint.probeProfileId);
  const labelsOpen = endpoint.labels.length > 0 || hasErrorsUnder(errors, path("labels"));

  return (
    <fieldset
      id={groupId}
      tabIndex={-1}
      className="flex min-w-0 flex-col gap-4 rounded-lg border border-line bg-surface p-5 shadow-card"
    >
      <legend className="sr-only">Endpoint {position}</legend>
      <div className="-mx-5 -mt-5 flex flex-wrap items-center justify-between gap-2 rounded-t-lg border-b border-line px-5 py-3">
        <p aria-hidden="true" className="text-heading font-semibold">
          Endpoint {position}
        </p>
        {onRemove !== undefined && (
          <Button variant="ghost" size="sm" className="text-danger" onClick={onRemove}>
            <Trash2 aria-hidden="true" />
            Remove endpoint {position}
          </Button>
        )}
      </div>
      <FieldErrors id={groupId} errors={groupErrors} />
      <div className="grid items-start gap-4 sm:grid-cols-[minmax(0,1fr)_minmax(0,2.5fr)]">
        <Field
          path={path("name")}
          label="Name"
          description={position === 1 ? undefined : "Unique in this stream, for example cdn-b."}
          errors={errorsFor(errors, path("name"))}
          required
        >
          {(control) => (
            <Input
              {...control}
              value={endpoint.name}
              autoComplete="off"
              onChange={(event) => onChange({ ...endpoint, name: event.target.value })}
            />
          )}
        </Field>
        <Field
          path={path("url")}
          label="URL"
          description="The playlist URL, http or https."
          errors={errorsFor(errors, path("url"))}
          required
        >
          {(control) => (
            <Input
              {...control}
              type="url"
              inputMode="url"
              value={endpoint.url}
              placeholder="https://cdn.example.com/live/master.m3u8"
              autoComplete="off"
              spellCheck={false}
              className="font-mono"
              onChange={(event) => onChange({ ...endpoint, url: event.target.value })}
            />
          )}
        </Field>
      </div>
      <div className="grid items-start gap-4 sm:grid-cols-2">
        <Field
          path={path("authProfileId")}
          label="Auth profile"
          description={
            selectedProfile === undefined
              ? "For streams that need a header, query parameter, cookie or token."
              : `Its credential is only sent to ${selectedProfile.allowed_hosts.join(", ")}.`
          }
          errors={errorsFor(errors, path("authProfileId"))}
        >
          {(control) => (
            <Select
              {...control}
              value={endpoint.authProfileId}
              onChange={(event) => onChange({ ...endpoint, authProfileId: event.target.value })}
            >
              <option value="">None</option>
              {authProfiles?.map((profile) => (
                <option key={profile.id} value={profile.id}>
                  {profile.name}
                </option>
              ))}
              {endpoint.authProfileId !== "" && selectedProfile === undefined && (
                <option value={endpoint.authProfileId}>
                  {authProfiles !== undefined
                    ? "A profile you cannot see"
                    : profilesUnread
                      ? "Not loaded"
                      : "Loading"}
                </option>
              )}
            </Select>
          )}
        </Field>
        <Field
          path={path("probeProfileId")}
          label="Probe profile"
          description={selectedProbe?.description ?? "How much of the stream is checked."}
          errors={errorsFor(errors, path("probeProfileId"))}
        >
          {(control) => (
            <Select
              {...control}
              value={endpoint.probeProfileId}
              onChange={(event) => onChange({ ...endpoint, probeProfileId: event.target.value })}
            >
              {endpoint.probeProfileId === "" && <option value="">Default</option>}
              {probeProfiles?.map((profile) => (
                <option key={profile.id} value={profile.id}>
                  {titleCase(profile.name)}
                </option>
              ))}
              {endpoint.probeProfileId !== "" && selectedProbe === undefined && (
                <option value={endpoint.probeProfileId}>
                  {probeProfiles === undefined ? "Loading" : "Unknown profile"}
                </option>
              )}
            </Select>
          )}
        </Field>
      </div>
      <EnabledToggle endpoint={endpoint} onChange={onChange} />
      <details open={labelsOpen} className="group rounded-md">
        <summary className="cursor-pointer text-sm font-semibold">
          Endpoint labels ({endpoint.labels.length})
        </summary>
        <div className="pt-3">
          <PairsEditor
            path={path("labels")}
            legend={`Labels of endpoint ${position}`}
            description="Optional, for example cdn=example-cdn or role=origin."
            rows={endpoint.labels}
            onChange={(labels) => onChange({ ...endpoint, labels })}
            noun="Endpoint label"
            nameLabel="Key"
            valueLabel="Value"
            errors={errorsFor(errors, path("labels"))}
          />
        </div>
      </details>
      {footer}
    </fieldset>
  );
}

function EnabledToggle({
  endpoint,
  onChange,
}: {
  endpoint: EndpointDraft;
  onChange: (endpoint: EndpointDraft) => void;
}) {
  const id = fieldId(`${endpointPath(endpoint.key)}.enabled`);
  return (
    <div className="flex items-start gap-2.5">
      <Checkbox
        {...controlProps(id, { description: true, errors: false })}
        className="mt-0.5"
        checked={endpoint.enabled}
        onChange={(event) => onChange({ ...endpoint, enabled: event.target.checked })}
      />
      <div className="flex flex-col">
        <label htmlFor={id} className="text-sm font-semibold">
          Enabled
        </label>
        <p id={`${id}-help`} className="text-sm text-muted">
          A disabled endpoint keeps its settings but is not probed.
        </p>
      </div>
    </div>
  );
}
