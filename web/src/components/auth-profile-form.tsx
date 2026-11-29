import { KeyRound, Plus, X } from "lucide-react";
import { type ReactNode, type Ref, useRef } from "react";
import type { CredentialSummary } from "@/api/client";
import {
  type AuthProfileDraft,
  CREDENTIAL_LISTS,
  CREDENTIAL_NOUNS,
  type CredentialList,
  credentialPath,
  hostPath,
  newHost,
} from "@/lib/auth-profile-draft";
import { errorsFor, type FormErrors } from "@/lib/form-errors";
import { ErrorSummary } from "./error-summary";
import { PairsEditor } from "./pairs-editor";
import { SecretInput } from "./secret-input";
import { Button } from "./ui/button";
import { controlProps, Field, FieldErrors, fieldId } from "./ui/field";
import { Input } from "./ui/input";

const LIST_LEGENDS: Record<CredentialList, string> = {
  headers: "Headers",
  queryParameters: "Query parameters",
  cookies: "Cookies",
};

/** How the error summary names a path of this form. */
export function describeAuthProfilePath(draft: AuthProfileDraft, path: string): string {
  if (path === "name") return "Name";
  if (path === hostPath()) return "Allowed hosts";
  const host = draft.allowedHosts.findIndex((h) => path === hostPath(h.key));
  if (host >= 0) return `Host ${host + 1}`;
  if (path === "credential") return "Credential";
  if (path === "credential.bearerToken") return "Bearer token";
  for (const list of CREDENTIAL_LISTS) {
    if (path === credentialPath(list)) return LIST_LEGENDS[list];
    const row = draft.credential[list].findIndex((r) => path === credentialPath(list, r.key));
    if (row >= 0) return `${CREDENTIAL_NOUNS[list].one} ${row + 1}`;
  }
  return path;
}

/** What a stored credential sets, by name only. */
export function credentialSummaryText(summary: CredentialSummary): string {
  const parts = [
    ...summary.header_names.map((name) => `header ${name}`),
    ...summary.query_parameter_names.map((name) => `query parameter ${name}`),
    ...summary.cookie_names.map((name) => `cookie ${name}`),
    ...(summary.bearer_token_set ? ["a bearer token"] : []),
  ];
  return parts.length === 0 ? "nothing" : parts.join(", ");
}

interface AuthProfileFormProps {
  draft: AuthProfileDraft;
  onChange: (draft: AuthProfileDraft) => void;
  errors: FormErrors;
  summaryRef: Ref<HTMLDivElement>;
  onSubmit: () => void;
  submitting: boolean;
  submitLabel: string;
  cancel: ReactNode;
  banner?: ReactNode;
  /** The stored credential when editing; undefined when adding a profile. */
  stored?: CredentialSummary;
  /** Starts a replacement: the stored names, each with an empty value to fill in. */
  onReplaceCredential?: () => void;
  /** Gives up a replacement and keeps the stored credential. */
  onKeepCredential?: () => void;
}

/**
 * Adds or edits an auth profile: the hosts its credential may go to, and the credential.
 * Values are typed hidden and exist only in this form until saved; the API never returns
 * them, so editing shows which names are set and replacing means typing every value again.
 */
export function AuthProfileForm({
  draft,
  onChange,
  errors,
  summaryRef,
  onSubmit,
  submitting,
  submitLabel,
  cancel,
  banner,
  stored,
  onReplaceCredential,
  onKeepCredential,
}: AuthProfileFormProps) {
  const setList = (list: CredentialList, rows: AuthProfileDraft["credential"][CredentialList]) =>
    onChange({ ...draft, credential: { ...draft.credential, [list]: rows } });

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
        labelFor={(path) => describeAuthProfilePath(draft, path)}
      />
      {banner}

      <section className="flex flex-col gap-5 rounded-lg border border-line bg-surface p-5 shadow-card">
        <Field
          path="name"
          label="Name"
          description="For example Example Sports CDN token."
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
        <HostsEditor draft={draft} onChange={onChange} errors={errors} />
      </section>

      <section
        aria-labelledby="credential-heading"
        className="flex flex-col gap-5 rounded-lg border border-line bg-surface p-5 shadow-card"
      >
        <div id={fieldId("credential")} tabIndex={-1} className="flex flex-col gap-1">
          <h2
            id="credential-heading"
            className="flex items-center gap-2 text-heading font-semibold"
          >
            <KeyRound className="size-4 text-muted" aria-hidden="true" />
            Credential
          </h2>
          <FieldErrors id={fieldId("credential")} errors={errorsFor(errors, "credential")} />
        </div>
        {stored !== undefined && !draft.replaceCredential ? (
          <div className="flex flex-col items-start gap-3">
            <p className="text-sm">
              Stored. Every request sends {credentialSummaryText(stored)}.{" "}
              <span className="text-muted">Values are never shown.</span>
            </p>
            {onReplaceCredential !== undefined && (
              <Button size="sm" onClick={onReplaceCredential}>
                Replace credential
              </Button>
            )}
          </div>
        ) : (
          <>
            <p className="text-sm text-muted">
              {stored === undefined
                ? "Values are stored encrypted and are never shown again after saving."
                : "Saving replaces the whole stored credential, so enter every value again. Values are never shown again after saving."}
            </p>
            {stored !== undefined && onKeepCredential !== undefined && (
              <div>
                <Button size="sm" variant="ghost" onClick={onKeepCredential}>
                  Keep the stored credential
                </Button>
              </div>
            )}
            {CREDENTIAL_LISTS.map((list) => (
              <PairsEditor
                key={list}
                path={credentialPath(list)}
                legend={LIST_LEGENDS[list]}
                rows={draft.credential[list]}
                onChange={(rows) => setList(list, rows)}
                noun={CREDENTIAL_NOUNS[list].one}
                nameLabel="Name"
                valueLabel="Value"
                namePlaceholder={
                  list === "headers" ? "X-Token" : list === "cookies" ? "session" : "token"
                }
                errors={errorsFor(errors, credentialPath(list))}
                rowErrors={(key) => errorsFor(errors, credentialPath(list, key))}
                secret
              />
            ))}
            <BearerToken draft={draft} onChange={onChange} errors={errors} />
          </>
        )}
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

function BearerToken({
  draft,
  onChange,
  errors,
}: {
  draft: AuthProfileDraft;
  onChange: (draft: AuthProfileDraft) => void;
  errors: FormErrors;
}) {
  const path = "credential.bearerToken";
  const id = fieldId(path);
  const messages = errorsFor(errors, path);
  return (
    <div className="flex flex-col gap-1.5">
      <label htmlFor={id} className="text-sm font-semibold">
        Bearer token
      </label>
      <SecretInput
        {...controlProps(id, { description: true, errors: messages.length > 0 })}
        valueName="bearer token"
        value={draft.credential.bearerToken}
        onChange={(event) =>
          onChange({
            ...draft,
            credential: { ...draft.credential, bearerToken: event.target.value },
          })
        }
      />
      <p id={`${id}-help`} className="text-sm text-muted">
        Optional. Sent as Authorization: Bearer and the token.
      </p>
      <FieldErrors id={id} errors={messages} />
    </div>
  );
}

function HostsEditor({
  draft,
  onChange,
  errors,
}: {
  draft: AuthProfileDraft;
  onChange: (draft: AuthProfileDraft) => void;
  errors: FormErrors;
}) {
  const id = fieldId(hostPath());
  const addRef = useRef<HTMLButtonElement>(null);
  const listErrors = errorsFor(errors, hostPath());
  const setHosts = (allowedHosts: AuthProfileDraft["allowedHosts"]) =>
    onChange({ ...draft, allowedHosts });
  return (
    <fieldset
      id={id}
      tabIndex={-1}
      aria-describedby={[`${id}-help`, listErrors.length > 0 ? `${id}-error` : ""]
        .filter(Boolean)
        .join(" ")}
      className="flex min-w-0 flex-col gap-2"
    >
      <legend className="mb-1.5 text-sm font-semibold">
        Allowed hosts <span className="font-normal text-muted">(required)</span>
      </legend>
      <p id={`${id}-help`} className="-mt-1 text-sm text-muted">
        The credential is only ever sent to these hosts: exact names such as cdn.example.com, or *.
        and a domain, such as *.example.com, for every host below it.
      </p>
      <FieldErrors id={id} errors={listErrors} />
      <ul className="flex flex-col gap-2">
        {draft.allowedHosts.map((host, index) => {
          const rowId = fieldId(hostPath(host.key));
          const messages = errorsFor(errors, hostPath(host.key));
          return (
            <li key={host.key} className="flex flex-col gap-1">
              <div className="flex items-center gap-2">
                <Input
                  id={rowId}
                  aria-label={`Host ${index + 1}`}
                  value={host.value}
                  placeholder="cdn.example.com"
                  autoComplete="off"
                  spellCheck={false}
                  className="font-mono"
                  {...(messages.length > 0
                    ? { "aria-invalid": true, "aria-describedby": `${rowId}-error` }
                    : {})}
                  onChange={(event) =>
                    setHosts(
                      draft.allowedHosts.map((h) =>
                        h.key === host.key ? { ...h, value: event.target.value } : h,
                      ),
                    )
                  }
                />
                <Button
                  variant="ghost"
                  size="icon"
                  aria-label={`Remove host ${index + 1}`}
                  onClick={() => {
                    setHosts(draft.allowedHosts.filter((h) => h.key !== host.key));
                    addRef.current?.focus();
                  }}
                >
                  <X aria-hidden="true" />
                </Button>
              </div>
              <FieldErrors id={rowId} errors={messages} />
            </li>
          );
        })}
      </ul>
      <div>
        <Button ref={addRef} size="sm" onClick={() => setHosts([...draft.allowedHosts, newHost()])}>
          <Plus aria-hidden="true" />
          Add host
        </Button>
      </div>
    </fieldset>
  );
}
