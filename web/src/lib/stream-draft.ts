/**
 * The add and edit form of a stream: a channel with its endpoints.
 *
 * A pure model, kept apart from the components so the parts that decide what reaches the API
 * (the create body, the minimal set of changes on save, where a server error belongs, and how
 * a version conflict is merged) are unit tested without rendering anything.
 */

import type {
  Channel,
  CreateChannel,
  CreateEndpoint,
  Endpoint,
  FieldError,
  NewEndpoint,
  UpdateChannel,
  UpdateEndpoint,
} from "@/api/client";
import { addError, FORM, type FormErrors, splitPosition } from "./form-errors";
import {
  duplicateRows,
  newKey,
  type PairRow,
  recordFromRows,
  rowsFromRecord,
  sameRecord,
} from "./pairs";

export interface EndpointDraft {
  /** Identity in the form. Saved endpoints use their id; new ones get a local key. */
  key: string;
  /** Null until the endpoint exists on the server. */
  id: string | null;
  /** The version read with the endpoint, sent back with an update or delete. */
  version: number | null;
  name: string;
  url: string;
  /** Empty for none. */
  authProfileId: string;
  /** Empty lets the server pick its default (the standard profile). */
  probeProfileId: string;
  enabled: boolean;
  labels: PairRow[];
}

export interface StreamDraft {
  name: string;
  labels: PairRow[];
  endpoints: EndpointDraft[];
}

/** What the server holds for one stream: the channel and every endpoint in it. */
export interface SavedStream {
  channel: Channel;
  endpoints: readonly Endpoint[];
}

export type EndpointField = "name" | "url" | "labels" | "authProfileId" | "probeProfileId";

/** Error path of an endpoint (its group) or of one of its fields. */
export function endpointPath(key: string, field?: EndpointField): string {
  return field === undefined ? `endpoints.${key}` : `endpoints.${key}.${field}`;
}

export function newEndpoint(probeProfileId: string, name = ""): EndpointDraft {
  return {
    key: newKey("endpoint"),
    id: null,
    version: null,
    name,
    url: "",
    authProfileId: "",
    probeProfileId,
    enabled: true,
    labels: [],
  };
}

/** One endpoint, already named: most streams are a single URL and need nothing more. */
export function emptyStream(probeProfileId: string): StreamDraft {
  return { name: "", labels: [], endpoints: [newEndpoint(probeProfileId, "primary")] };
}

function endpointFromSaved(endpoint: Endpoint, key: string = endpoint.id): EndpointDraft {
  return {
    key,
    id: endpoint.id,
    version: endpoint.version,
    name: endpoint.name,
    url: endpoint.source.url,
    authProfileId: endpoint.auth_profile_id ?? "",
    probeProfileId: endpoint.probe_profile_id,
    enabled: endpoint.enabled,
    labels: rowsFromRecord(endpoint.labels),
  };
}

export function draftFromSaved(channel: Channel, endpoints: readonly Endpoint[]): StreamDraft {
  return {
    name: channel.name,
    labels: rowsFromRecord(channel.labels),
    endpoints: endpoints.map((endpoint) => endpointFromSaved(endpoint)),
  };
}

function checkLabels(errors: FormErrors, path: string, rows: readonly PairRow[]): FormErrors {
  let next = errors;
  rows.forEach((row, index) => {
    if (row.name.trim() === "" && row.value !== "") {
      next = addError(next, path, `Label ${index + 1} has a value but no key.`);
    }
  });
  const positions = new Map(rows.map((row, index) => [row.key, index + 1]));
  for (const [key, first] of duplicateRows(rows, { ignoreCase: false })) {
    next = addError(next, path, `Label ${positions.get(key)} repeats the key of label ${first}.`);
  }
  return next;
}

/**
 * What the form checks before sending: only what the operator must fill in, and repeated label
 * keys, which a JSON object would silently merge. Every other rule is the server's, so the two
 * cannot drift; its answers are routed to the fields by `streamCreateErrors` and friends.
 */
export function validateStream(draft: StreamDraft): FormErrors {
  let errors: FormErrors = {};
  if (draft.name.trim() === "") {
    errors = addError(errors, "name", "Enter a name.");
  }
  errors = checkLabels(errors, "labels", draft.labels);
  if (draft.endpoints.length === 0) {
    errors = addError(errors, "endpoints", "Add at least one endpoint.");
  }
  for (const endpoint of draft.endpoints) {
    if (endpoint.name.trim() === "") {
      errors = addError(errors, endpointPath(endpoint.key, "name"), "Enter a name.");
    }
    if (endpoint.url.trim() === "") {
      errors = addError(errors, endpointPath(endpoint.key, "url"), "Enter the playlist URL.");
    }
    errors = checkLabels(errors, endpointPath(endpoint.key, "labels"), endpoint.labels);
  }
  return errors;
}

function toNewEndpoint(endpoint: EndpointDraft): NewEndpoint {
  return {
    name: endpoint.name.trim(),
    labels: recordFromRows(endpoint.labels),
    source: { kind: "static", url: endpoint.url.trim() },
    auth_profile_id: endpoint.authProfileId === "" ? null : endpoint.authProfileId,
    ...(endpoint.probeProfileId === "" ? {} : { probe_profile_id: endpoint.probeProfileId }),
    enabled: endpoint.enabled,
  };
}

/** The one request that creates the stream and its endpoints, all or nothing. */
export function toCreateChannel(draft: StreamDraft): CreateChannel {
  return {
    name: draft.name.trim(),
    labels: recordFromRows(draft.labels),
    endpoints: draft.endpoints.map(toNewEndpoint),
  };
}

/** API field of an endpoint request to the form field that shows its error. */
const ENDPOINT_FIELDS: Readonly<Record<string, EndpointField>> = {
  name: "name",
  source: "url",
  "source.url": "url",
  "source.kind": "url",
  labels: "labels",
  auth_profile_id: "authProfileId",
  probe_profile_id: "probeProfileId",
};

function endpointFieldOf(apiField: string): EndpointField | undefined {
  return Object.hasOwn(ENDPOINT_FIELDS, apiField) ? ENDPOINT_FIELDS[apiField] : undefined;
}

/**
 * Routes the field errors of a refused create. The API reports an inline endpoint's error as
 * `endpoints.<field>` with its 1-based position at the start of the reason (`endpoint 2: ...`,
 * or `entry 2: ...` when the body itself was malformed), so the position picks the endpoint.
 * An error without a position stays on the endpoints section, worded as the server sent it.
 */
export function streamCreateErrors(
  fieldErrors: readonly FieldError[],
  draft: StreamDraft,
): FormErrors {
  let errors: FormErrors = {};
  for (const { field, reason } of fieldErrors) {
    if (field === "name" || field === "labels") {
      errors = addError(errors, field, reason);
    } else if (field === "endpoints" || field.startsWith("endpoints.")) {
      const located = splitPosition(reason, ["endpoint", "entry"]);
      const target = located === undefined ? undefined : draft.endpoints[located.position - 1];
      if (located !== undefined && target !== undefined) {
        const sub = endpointFieldOf(field.slice("endpoints.".length));
        errors = addError(errors, endpointPath(target.key, sub), located.reason);
      } else {
        errors = addError(errors, "endpoints", reason);
      }
    } else {
      errors = addError(errors, FORM, `${field}: ${reason}`);
    }
  }
  return errors;
}

/** Routes the field errors of a refused channel update. */
export function channelUpdateErrors(fieldErrors: readonly FieldError[]): FormErrors {
  let errors: FormErrors = {};
  for (const { field, reason } of fieldErrors) {
    errors =
      field === "name" || field === "labels"
        ? addError(errors, field, reason)
        : addError(errors, FORM, `${field}: ${reason}`);
  }
  return errors;
}

/** Routes the field errors of a refused single-endpoint create or update to that endpoint. */
export function endpointErrors(fieldErrors: readonly FieldError[], key: string): FormErrors {
  let errors: FormErrors = {};
  for (const { field, reason } of fieldErrors) {
    const sub = endpointFieldOf(field);
    errors =
      sub === undefined
        ? addError(errors, endpointPath(key), `${field}: ${reason}`)
        : addError(errors, endpointPath(key, sub), reason);
  }
  return errors;
}

export type SaveOp =
  | { kind: "update-channel"; body: UpdateChannel }
  | { kind: "delete-endpoint"; key: string; id: string; version: number }
  | { kind: "update-endpoint"; key: string; id: string; body: UpdateEndpoint }
  | { kind: "create-endpoint"; key: string; body: CreateEndpoint };

/**
 * A name for an endpoint to hold for a moment while a ring of renames goes round (see
 * `planStreamSave`). It keeps to the API's rules for endpoint names (`EndpointName` in the
 * domain crate: 1 to 100 characters after trimming, no control characters, unique in the
 * channel ignoring case) and carries the endpoint's own id, a UUID, so it is no other endpoint's
 * name unless an operator typed that id.
 *
 * A save that stops after an endpoint took this name leaves it there until saving again
 * finishes the rename, and a reload in between shows it. That is acceptable for a state one
 * failed request long, and the name says what was happening.
 */
export function temporaryEndpointName(id: string): string {
  return `renaming ${id}`;
}

function endpointChanges(
  base: EndpointDraft,
  draft: EndpointDraft,
): Omit<UpdateEndpoint, "version"> {
  const changes: Omit<UpdateEndpoint, "version"> = {};
  if (draft.name.trim() !== base.name) changes.name = draft.name.trim();
  if (draft.url.trim() !== base.url) changes.source = { kind: "static", url: draft.url.trim() };
  if (!sameRecord(recordFromRows(draft.labels), recordFromRows(base.labels))) {
    changes.labels = recordFromRows(draft.labels);
  }
  if (draft.authProfileId !== base.authProfileId) {
    // The API reads null as "no auth profile" and a missing field as "unchanged".
    changes.auth_profile_id = draft.authProfileId === "" ? null : draft.authProfileId;
  }
  if (draft.probeProfileId !== "" && draft.probeProfileId !== base.probeProfileId) {
    changes.probe_profile_id = draft.probeProfileId;
  }
  if (draft.enabled !== base.enabled) changes.enabled = draft.enabled;
  return changes;
}

/** One endpoint's changes, before they are put in an order the API accepts. */
interface PlannedUpdate {
  key: string;
  id: string;
  version: number;
  changes: Omit<UpdateEndpoint, "version">;
  /** The name the server holds for it now. */
  saved: string;
}

/** Endpoint names are unique in a channel ignoring case, so they are compared that way. */
function nameKey(name: string): string {
  return name.trim().toLowerCase();
}

/**
 * The updates in an order the API accepts one request at a time. Names stay unique in the
 * channel after every request, so an update that takes a name goes after the update that frees
 * it (deletes, which free names too, have gone first). Each update waits on at most one other,
 * the holder of the name it takes, so the waits form chains, sent from their far end, and
 * rings (a swap, or longer), where no update can go first: one endpoint of the ring moves to a
 * temporary name, the rest go round, and it takes its new name last. Updates that wait on
 * nothing keep the form's order.
 */
function orderUpdates(updates: readonly PlannedUpdate[]): SaveOp[] {
  const taken = (update: PlannedUpdate) =>
    typeof update.changes.name === "string" ? nameKey(update.changes.name) : undefined;
  const frees = (update: PlannedUpdate) => {
    const name = taken(update);
    return name !== undefined && name !== nameKey(update.saved);
  };
  // Only a holder with an update of its own can be waited on: one this save leaves alone keeps
  // its name, and a deleted one has freed it already.
  const holders = new Map(updates.map((update) => [nameKey(update.saved), update]));
  const waitsOn = (update: PlannedUpdate): PlannedUpdate | undefined => {
    const name = taken(update);
    const holder = name === undefined ? undefined : holders.get(name);
    // A holder that keeps the name never frees it: no order helps, and the API's refusal is
    // shown on this endpoint's name. That covers an update taking its own name in a new case.
    return holder !== undefined && frees(holder) ? holder : undefined;
  };

  const ops: SaveOp[] = [];
  const sent = new Set<PlannedUpdate>();
  const send = (update: PlannedUpdate) => {
    sent.add(update);
    ops.push({
      kind: "update-endpoint",
      key: update.key,
      id: update.id,
      body: { version: update.version, ...update.changes },
    });
  };
  for (const start of updates) {
    if (sent.has(start)) continue;
    // Follow the waits until an update with nothing left to wait on, or back onto the path.
    const path: PlannedUpdate[] = [];
    let next: PlannedUpdate | undefined = start;
    while (next !== undefined && !sent.has(next) && !path.includes(next)) {
      path.push(next);
      next = waitsOn(next);
    }
    const parked = next !== undefined && !sent.has(next) ? next : undefined;
    if (parked === undefined) {
      for (const update of path.reverse()) send(update);
      continue;
    }
    const ring = path.indexOf(parked);
    ops.push({
      kind: "update-endpoint",
      key: parked.key,
      id: parked.id,
      body: { version: parked.version, name: temporaryEndpointName(parked.id) },
    });
    for (const update of path.slice(ring + 1).reverse()) send(update);
    // Planned at the version read; `atSavedVersion` sends it at the one the move returned.
    send(parked);
    for (const update of path.slice(0, ring).reverse()) send(update);
  }
  return ops;
}

/**
 * The requests that turn `base` (what was read, at `channelVersion`) into `draft`, sending only
 * what changed. The API has no request that saves a channel and its endpoints together, so this
 * is a sequence: the channel first, then deletes (so a removed endpoint's name is free for a
 * renamed or new one), then updates, ordered so each name is free before it is taken
 * (`orderUpdates`), then creates.
 */
export function planStreamSave(
  channelId: string,
  base: StreamDraft,
  channelVersion: number,
  draft: StreamDraft,
): SaveOp[] {
  const ops: SaveOp[] = [];
  const channelChanges: Omit<UpdateChannel, "version"> = {};
  if (draft.name.trim() !== base.name) channelChanges.name = draft.name.trim();
  if (!sameRecord(recordFromRows(draft.labels), recordFromRows(base.labels))) {
    channelChanges.labels = recordFromRows(draft.labels);
  }
  if (Object.keys(channelChanges).length > 0) {
    ops.push({ kind: "update-channel", body: { version: channelVersion, ...channelChanges } });
  }

  const kept = new Set(draft.endpoints.flatMap((endpoint) => endpoint.id ?? []));
  for (const endpoint of base.endpoints) {
    if (endpoint.id !== null && endpoint.version !== null && !kept.has(endpoint.id)) {
      ops.push({
        kind: "delete-endpoint",
        key: endpoint.key,
        id: endpoint.id,
        version: endpoint.version,
      });
    }
  }

  const baseById = new Map(base.endpoints.map((endpoint) => [endpoint.id, endpoint]));
  const updates: PlannedUpdate[] = [];
  for (const endpoint of draft.endpoints) {
    const original = endpoint.id === null ? undefined : baseById.get(endpoint.id);
    if (endpoint.id === null || original === undefined) {
      continue;
    }
    const version = original.version ?? endpoint.version;
    const changes = endpointChanges(original, endpoint);
    if (version !== null && Object.keys(changes).length > 0) {
      updates.push({ key: endpoint.key, id: endpoint.id, version, changes, saved: original.name });
    }
  }
  ops.push(...orderUpdates(updates));

  for (const endpoint of draft.endpoints) {
    if (endpoint.id === null) {
      ops.push({
        kind: "create-endpoint",
        key: endpoint.key,
        body: { channel_id: channelId, ...toNewEndpoint(endpoint) },
      });
    }
  }
  return ops;
}

/** Where a save stands: what the server now holds and what the operator still wants. */
export interface SaveState {
  base: StreamDraft;
  channelVersion: number;
  draft: StreamDraft;
}

/**
 * A request as it goes out. An endpoint this save already wrote (one moved to a temporary name
 * to break a ring of renames) is sent at the version that write returned, which the plan, made
 * before anything was sent, cannot know. Every other request goes out as planned: `state.base`
 * still holds the version it was planned with.
 */
export function atSavedVersion(state: SaveState, op: SaveOp): SaveOp {
  if (op.kind !== "update-endpoint") {
    return op;
  }
  const version = state.base.endpoints.find((endpoint) => endpoint.id === op.id)?.version;
  return version === undefined || version === null ? op : { ...op, body: { ...op.body, version } };
}

/**
 * Records one request that succeeded, so a later failure leaves `base` equal to what the server
 * holds and saving again sends only what is still missing.
 */
export function applySaved(
  state: SaveState,
  op: SaveOp,
  saved: Channel | Endpoint | undefined,
): SaveState {
  switch (op.kind) {
    case "update-channel": {
      const channel = saved as Channel;
      return {
        ...state,
        channelVersion: channel.version,
        base: { ...state.base, name: channel.name, labels: rowsFromRecord(channel.labels) },
      };
    }
    case "delete-endpoint":
      return {
        ...state,
        base: {
          ...state.base,
          endpoints: state.base.endpoints.filter((endpoint) => endpoint.id !== op.id),
        },
      };
    case "update-endpoint":
    case "create-endpoint": {
      const endpoint = saved as Endpoint;
      const stored = endpointFromSaved(endpoint, op.key);
      const others = state.base.endpoints.filter((e) => e.id !== endpoint.id);
      return {
        ...state,
        base: { ...state.base, endpoints: [...others, stored] },
        draft: {
          ...state.draft,
          endpoints: state.draft.endpoints.map((e) =>
            e.key === op.key ? { ...e, id: endpoint.id, version: endpoint.version } : e,
          ),
        },
      };
    }
  }
}

/**
 * When a save comes back: the operator's draft as it is now, on top of what the save recorded
 * (`saved`), if they changed it while the save was on its way; null when they changed nothing.
 * `sent` is the draft the save was planned from. Endpoints the save wrote take the id and
 * version it returned, so the next save updates them rather than creating them again; the rest
 * is the operator's, and the next plan sends what still differs from `saved.base`.
 */
export function streamEditsMadeWhileSaving(
  saved: SaveState,
  sent: StreamDraft,
  current: StreamDraft,
): SaveState | null {
  if (JSON.stringify(sent) === JSON.stringify(current)) return null;
  const recorded = new Map(saved.draft.endpoints.map((endpoint) => [endpoint.key, endpoint]));
  return {
    ...saved,
    draft: {
      ...current,
      endpoints: current.endpoints.map((endpoint) => {
        const written = recorded.get(endpoint.key);
        return written === undefined
          ? endpoint
          : { ...endpoint, id: written.id, version: written.version };
      }),
    },
  };
}

/** The operator's value where they changed it, the latest value where they did not. */
function pick<T>(mine: T, original: T, theirs: T, same: (a: T, b: T) => boolean): T {
  return same(mine, original) ? theirs : mine;
}

const sameValue = <T>(a: T, b: T) => a === b;
const sameRows = (a: readonly PairRow[], b: readonly PairRow[]) =>
  sameRecord(recordFromRows(a), recordFromRows(b));

function endpointChanged(original: EndpointDraft, mine: EndpointDraft): boolean {
  return Object.keys(endpointChanges(original, mine)).length > 0;
}

export interface MergedStream extends SaveState {
  /** What happened to the operator's edits that could not be kept, in plain words. */
  notes: string[];
}

/**
 * After a version conflict: the latest stream with the operator's edits laid on top, field by
 * field. A field they changed keeps their value; every other field takes the latest one, so a
 * colleague's unrelated change is not reverted by saving again. Endpoints the operator added or
 * removed stay added or removed; endpoints someone else added appear; an endpoint someone else
 * deleted is dropped and named in `notes`.
 */
export function mergeAfterConflict(
  base: StreamDraft,
  draft: StreamDraft,
  latest: SavedStream,
): MergedStream {
  const latestDraft = draftFromSaved(latest.channel, latest.endpoints);
  const originals = new Map(base.endpoints.map((endpoint) => [endpoint.id, endpoint]));
  const latestById = new Map(latestDraft.endpoints.map((endpoint) => [endpoint.id, endpoint]));
  const mineIds = new Set(draft.endpoints.map((endpoint) => endpoint.id));
  const notes: string[] = [];

  const endpoints: EndpointDraft[] = [];
  for (const mine of draft.endpoints) {
    if (mine.id === null) {
      endpoints.push(mine);
      continue;
    }
    const original = originals.get(mine.id);
    const theirs = latestById.get(mine.id);
    if (theirs === undefined) {
      const name = original?.name ?? mine.name;
      notes.push(
        original !== undefined && endpointChanged(original, mine)
          ? `Endpoint ${name} was deleted by someone else, so your changes to it were dropped.`
          : `Endpoint ${name} was deleted by someone else.`,
      );
      continue;
    }
    if (original === undefined) {
      endpoints.push({ ...theirs, key: mine.key });
      continue;
    }
    endpoints.push({
      key: mine.key,
      id: theirs.id,
      version: theirs.version,
      name: pick(mine.name, original.name, theirs.name, sameValue),
      url: pick(mine.url, original.url, theirs.url, sameValue),
      authProfileId: pick(
        mine.authProfileId,
        original.authProfileId,
        theirs.authProfileId,
        sameValue,
      ),
      probeProfileId: pick(
        mine.probeProfileId,
        original.probeProfileId,
        theirs.probeProfileId,
        sameValue,
      ),
      enabled: pick(mine.enabled, original.enabled, theirs.enabled, sameValue),
      labels: pick(mine.labels, original.labels, theirs.labels, sameRows),
    });
  }
  for (const theirs of latestDraft.endpoints) {
    if (!originals.has(theirs.id) && !mineIds.has(theirs.id)) {
      endpoints.push(theirs);
    }
  }

  return {
    base: latestDraft,
    channelVersion: latest.channel.version,
    draft: {
      name: pick(draft.name, base.name, latestDraft.name, sameValue),
      labels: pick(draft.labels, base.labels, latestDraft.labels, sameRows),
      endpoints,
    },
    notes,
  };
}
