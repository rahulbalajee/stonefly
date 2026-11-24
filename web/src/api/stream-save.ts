/**
 * Saving an edited stream. The API saves a channel and each endpoint separately, so an edit is
 * a sequence of requests (`planStreamSave`). Each success is recorded before the next request
 * goes out: when one fails, the form still knows what the server holds, and saving again sends
 * only what is missing instead of repeating what already landed. Recording also gives a second
 * request to the same endpoint (after a move to a temporary name) the version the first
 * returned (`atSavedVersion`).
 */

import { addError, FORM, type FormErrors } from "@/lib/form-errors";
import {
  applySaved,
  atSavedVersion,
  channelUpdateErrors,
  endpointErrors,
  endpointPath,
  type SaveOp,
  type SaveState,
  type StreamDraft,
  streamCreateErrors,
} from "@/lib/stream-draft";
import { type ApiClient, ApiError, type Channel, type Endpoint, unwrap } from "./client";

export type SaveOutcome =
  | { kind: "saved"; state: SaveState }
  | { kind: "failed"; state: SaveState; op: SaveOp; error: unknown };

async function run(
  api: ApiClient,
  channelId: string,
  op: SaveOp,
): Promise<Channel | Endpoint | undefined> {
  switch (op.kind) {
    case "update-channel":
      return unwrap(
        await api.PATCH("/api/v1/channels/{id}", {
          params: { path: { id: channelId } },
          body: op.body,
        }),
      );
    case "delete-endpoint":
      unwrap(
        await api.DELETE("/api/v1/endpoints/{id}", {
          params: { path: { id: op.id }, query: { version: op.version } },
        }),
      );
      return undefined;
    case "update-endpoint":
      return unwrap(
        await api.PATCH("/api/v1/endpoints/{id}", {
          params: { path: { id: op.id } },
          body: op.body,
        }),
      );
    case "create-endpoint":
      return unwrap(await api.POST("/api/v1/endpoints", { body: op.body }));
  }
}

export async function saveStream(
  api: ApiClient,
  channelId: string,
  ops: readonly SaveOp[],
  initial: SaveState,
): Promise<SaveOutcome> {
  let state = initial;
  for (const op of ops) {
    try {
      state = applySaved(state, op, await run(api, channelId, atSavedVersion(state, op)));
    } catch (error) {
      return { kind: "failed", state, op, error };
    }
  }
  return { kind: "saved", state };
}

export interface FailureView {
  errors: FormErrors;
  /** The stream changed on the server since it was read: offer to merge and try again. */
  conflict: boolean;
}

function messageOf(error: unknown): string {
  if (error instanceof ApiError) {
    const id = error.requestId === undefined ? "" : ` (request id ${error.requestId})`;
    return `${error.detail ?? error.message}${id}`;
  }
  return error instanceof Error ? error.message : "Something went wrong.";
}

/** Where the failure of one save request belongs on the form. */
export function saveFailureView(op: SaveOp, error: unknown): FailureView {
  if (!(error instanceof ApiError)) {
    return { errors: addError({}, FORM, messageOf(error)), conflict: false };
  }
  // A missing endpoint means someone deleted it after it was read: the same remedy as a
  // version conflict, reload and merge.
  const vanished =
    error.status === 404 && (op.kind === "update-endpoint" || op.kind === "delete-endpoint");
  if (error.isVersionConflict || vanished) {
    return { errors: {}, conflict: true };
  }
  if (error.status === 422 && error.fieldErrors.length > 0) {
    return {
      errors:
        op.kind === "update-channel"
          ? channelUpdateErrors(error.fieldErrors)
          : endpointErrors(error.fieldErrors, op.key),
      conflict: false,
    };
  }
  // A plain 409 on a save is a taken name (the API words it with the name).
  if (error.status === 409 && error.code === "conflict") {
    const path =
      op.kind === "update-channel"
        ? "name"
        : op.kind === "delete-endpoint"
          ? FORM
          : endpointPath(op.key, "name");
    return { errors: addError({}, path, messageOf(error)), conflict: false };
  }
  return { errors: addError({}, FORM, messageOf(error)), conflict: false };
}

/** Where the failure of the create request belongs on the form. */
export function createFailureErrors(error: unknown, draft: StreamDraft): FormErrors {
  if (error instanceof ApiError && error.status === 422 && error.fieldErrors.length > 0) {
    return streamCreateErrors(error.fieldErrors, draft);
  }
  if (error instanceof ApiError && error.status === 409 && error.code === "conflict") {
    return addError({}, "name", messageOf(error));
  }
  return addError({}, FORM, messageOf(error));
}
