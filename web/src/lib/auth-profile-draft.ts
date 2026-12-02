/**
 * The add and edit form of an auth profile.
 *
 * Secret values exist only while the operator types them: a profile read from the API carries
 * the names it sets and never a value, so an edit starts with the names and empty values, and
 * the stored credential is left alone unless the operator chooses to replace all of it (the
 * API's rule: sending a credential replaces the whole stored one).
 */

import type {
  AuthProfile,
  CreateAuthProfile,
  CredentialInput,
  CredentialSummary,
  FieldError,
  UpdateAuthProfile,
} from "@/api/client";
import { addError, FORM, type FormErrors, splitPosition } from "./form-errors";
import { duplicateRows, isBlankRow, newKey, newRow, type PairRow, recordFromRows } from "./pairs";

export interface HostRow {
  key: string;
  value: string;
}

export type CredentialList = "headers" | "queryParameters" | "cookies";

export const CREDENTIAL_LISTS: readonly CredentialList[] = [
  "headers",
  "queryParameters",
  "cookies",
];

export interface CredentialDraft {
  headers: PairRow[];
  queryParameters: PairRow[];
  cookies: PairRow[];
  bearerToken: string;
}

export interface AuthProfileDraft {
  name: string;
  allowedHosts: HostRow[];
  /** Always true for a new profile; on edit, true once the operator replaces the credential. */
  replaceCredential: boolean;
  /** Whether the stored credential has a bearer token. Never the token itself. */
  bearerTokenSet: boolean;
  credential: CredentialDraft;
}

/** How each list is named in the form and in the API's position-prefixed reasons. */
export const CREDENTIAL_NOUNS: Readonly<
  Record<CredentialList, { one: string; apiField: string; apiNoun: string }>
> = {
  headers: { one: "Header", apiField: "credential.headers", apiNoun: "header" },
  queryParameters: {
    one: "Query parameter",
    apiField: "credential.query_parameters",
    apiNoun: "query parameter",
  },
  cookies: { one: "Cookie", apiField: "credential.cookies", apiNoun: "cookie" },
};

/** Header names are case-insensitive in HTTP; query parameter and cookie names are not. */
const IGNORE_CASE: Readonly<Record<CredentialList, boolean>> = {
  headers: true,
  queryParameters: false,
  cookies: false,
};

export function hostPath(key?: string): string {
  return key === undefined ? "allowedHosts" : `allowedHosts.${key}`;
}

export function credentialPath(list: CredentialList, key?: string): string {
  return key === undefined ? `credential.${list}` : `credential.${list}.${key}`;
}

export function newHost(value = ""): HostRow {
  return { key: newKey("host"), value };
}

export function emptyAuthProfile(): AuthProfileDraft {
  return {
    name: "",
    allowedHosts: [newHost()],
    replaceCredential: true,
    bearerTokenSet: false,
    credential: { headers: [newRow()], queryParameters: [], cookies: [], bearerToken: "" },
  };
}

/** The stored credential's names with empty values, ready to be filled in if it is replaced. */
function credentialFromSummary(summary: CredentialSummary): CredentialDraft {
  const rows = (names: readonly string[]) => names.map((name) => newRow(name, ""));
  return {
    headers: rows(summary.header_names),
    queryParameters: rows(summary.query_parameter_names),
    cookies: rows(summary.cookie_names),
    bearerToken: "",
  };
}

export function draftFromProfile(profile: AuthProfile): AuthProfileDraft {
  return {
    name: profile.name,
    allowedHosts: profile.allowed_hosts.map((host) => newHost(host)),
    replaceCredential: false,
    bearerTokenSet: profile.credential.bearer_token_set,
    credential: credentialFromSummary(profile.credential),
  };
}

function sentHosts(draft: AuthProfileDraft): string[] {
  return draft.allowedHosts.map((host) => host.value.trim()).filter((host) => host !== "");
}

function sentHostRows(draft: AuthProfileDraft): HostRow[] {
  return draft.allowedHosts.filter((host) => host.value.trim() !== "");
}

/** Only what the operator must fill in, and repeated names a JSON object would merge. */
export function validateAuthProfile(draft: AuthProfileDraft): FormErrors {
  let errors: FormErrors = {};
  if (draft.name.trim() === "") {
    errors = addError(errors, "name", "Enter a name.");
  }
  if (sentHosts(draft).length === 0) {
    errors = addError(errors, hostPath(), "Add at least one host.");
  }
  if (!draft.replaceCredential) {
    return errors;
  }
  let entries = 0;
  for (const list of CREDENTIAL_LISTS) {
    const rows = draft.credential[list];
    const { one } = CREDENTIAL_NOUNS[list];
    for (const row of rows) {
      if (isBlankRow(row)) continue;
      entries += 1;
      if (row.name.trim() === "") {
        errors = addError(errors, credentialPath(list, row.key), "Enter a name.");
      }
      if (row.value === "") {
        errors = addError(errors, credentialPath(list, row.key), "Enter a value.");
      }
    }
    const positions = new Map(rows.map((row, index) => [row.key, index + 1]));
    for (const [key, first] of duplicateRows(rows, { ignoreCase: IGNORE_CASE[list] })) {
      errors = addError(
        errors,
        credentialPath(list, key),
        `${one} ${positions.get(key)} repeats ${one.toLowerCase()} ${first}.`,
      );
    }
  }
  if (entries === 0 && draft.credential.bearerToken === "") {
    errors = addError(
      errors,
      "credential",
      "Add at least one header, query parameter, cookie or bearer token.",
    );
  }
  return errors;
}

function toCredentialInput(credential: CredentialDraft): CredentialInput {
  return {
    kind: "static",
    headers: recordFromRows(credential.headers),
    query_parameters: recordFromRows(credential.queryParameters),
    cookies: recordFromRows(credential.cookies),
    ...(credential.bearerToken === "" ? {} : { bearer_token: credential.bearerToken }),
  };
}

export function toCreateAuthProfile(draft: AuthProfileDraft): CreateAuthProfile {
  return {
    name: draft.name.trim(),
    allowed_hosts: sentHosts(draft),
    credential: toCredentialInput(draft.credential),
  };
}

function sameList(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((value, index) => value === b[index]);
}

/** The changes to send, or null when nothing changed. The credential only when replaced. */
export function toUpdateAuthProfile(
  base: AuthProfile,
  draft: AuthProfileDraft,
): UpdateAuthProfile | null {
  const update: UpdateAuthProfile = { version: base.version };
  if (draft.name.trim() !== base.name) update.name = draft.name.trim();
  const hosts = sentHosts(draft);
  if (!sameList(hosts, base.allowed_hosts)) update.allowed_hosts = hosts;
  if (draft.replaceCredential) update.credential = toCredentialInput(draft.credential);
  return Object.keys(update).length > 1 ? update : null;
}

/**
 * The row an API position names: positions count the entries as sent, which is the order of
 * the JSON object's keys (integer-like names first, as JavaScript orders them), without blanks.
 */
function rowAtSentPosition(rows: readonly PairRow[], position: number): PairRow | undefined {
  const name = Object.keys(recordFromRows(rows))[position - 1];
  return name === undefined
    ? undefined
    : rows.find((row) => !isBlankRow(row) && row.name.trim() === name);
}

/** Routes the field errors of a refused create or update to the form's fields and rows. */
export function authProfileErrors(
  fieldErrors: readonly FieldError[],
  draft: AuthProfileDraft,
): FormErrors {
  let errors: FormErrors = {};
  for (const { field, reason } of fieldErrors) {
    if (field === "name") {
      errors = addError(errors, "name", reason);
      continue;
    }
    if (field === "allowed_hosts") {
      const located = splitPosition(reason, ["host"]);
      const row = located === undefined ? undefined : sentHostRows(draft)[located.position - 1];
      errors =
        located !== undefined && row !== undefined
          ? addError(errors, hostPath(row.key), located.reason)
          : addError(errors, hostPath(), reason);
      continue;
    }
    const list = CREDENTIAL_LISTS.find((l) => CREDENTIAL_NOUNS[l].apiField === field);
    if (list !== undefined) {
      const located = splitPosition(reason, [CREDENTIAL_NOUNS[list].apiNoun]);
      const row =
        located === undefined
          ? undefined
          : rowAtSentPosition(draft.credential[list], located.position);
      errors =
        located !== undefined && row !== undefined
          ? addError(errors, credentialPath(list, row.key), located.reason)
          : addError(errors, credentialPath(list), reason);
      continue;
    }
    if (field === "credential.bearer_token") {
      errors = addError(errors, "credential.bearerToken", reason);
    } else if (field === "credential") {
      errors = addError(errors, "credential", reason);
    } else if (field.startsWith("credential.")) {
      errors = addError(errors, "credential", `${field}: ${reason}`);
    } else {
      errors = addError(errors, FORM, `${field}: ${reason}`);
    }
  }
  return errors;
}

/**
 * After a version conflict: the latest profile with the operator's edits on top. A field they
 * changed keeps their value; the others take the latest. A credential they were typing stays
 * as typed; otherwise the latest stored names are shown.
 */
export function mergeAuthProfileAfterConflict(
  base: AuthProfile,
  draft: AuthProfileDraft,
  latest: AuthProfile,
): AuthProfileDraft {
  const hostsChanged = !sameList(sentHosts(draft), base.allowed_hosts);
  return {
    name: draft.name !== base.name ? draft.name : latest.name,
    allowedHosts: hostsChanged
      ? draft.allowedHosts
      : latest.allowed_hosts.map((host) => newHost(host)),
    replaceCredential: draft.replaceCredential,
    bearerTokenSet: latest.credential.bearer_token_set,
    credential: draft.replaceCredential
      ? draft.credential
      : credentialFromSummary(latest.credential),
  };
}

function same(a: unknown, b: unknown): boolean {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * When a save comes back: what the operator changed while it was on its way, on top of what
 * the server stored, or null when they changed nothing (the form then shows what is stored).
 * `sent` is the draft the save was made from, `current` the form's draft now. A field changed
 * since keeps its new value; the others take what is stored. A credential that went with the
 * save is not kept, so its typed values are dropped as after any save; one changed since stays
 * as typed, to be sent with the next save.
 */
export function authProfileEditsMadeWhileSaving(
  sent: AuthProfileDraft,
  current: AuthProfileDraft,
  stored: AuthProfile,
): AuthProfileDraft | null {
  if (same(sent, current)) return null;
  const fresh = draftFromProfile(stored);
  const credentialChanged =
    current.replaceCredential !== sent.replaceCredential ||
    !same(current.credential, sent.credential);
  const replacing = credentialChanged && current.replaceCredential;
  return {
    name: current.name !== sent.name ? current.name : fresh.name,
    allowedHosts: same(current.allowedHosts, sent.allowedHosts)
      ? fresh.allowedHosts
      : current.allowedHosts,
    replaceCredential: replacing,
    bearerTokenSet: fresh.bearerTokenSet,
    credential: replacing ? current.credential : fresh.credential,
  };
}
