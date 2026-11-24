import { type AuthProfileDraft, authProfileErrors } from "@/lib/auth-profile-draft";
import { addError, FORM, type FormErrors } from "@/lib/form-errors";
import { ApiError } from "./client";

export interface AuthProfileFailure {
  errors: FormErrors;
  /** Saved over a version someone else replaced: offer to reload and merge. */
  conflict: boolean;
}

/** Where a refused create or update of an auth profile belongs on the form. */
export function authProfileFailure(
  error: unknown,
  draft: AuthProfileDraft,
  { creating }: { creating: boolean },
): AuthProfileFailure {
  if (!(error instanceof ApiError)) {
    const message = error instanceof Error ? error.message : "Something went wrong.";
    return { errors: addError({}, FORM, message), conflict: false };
  }
  if (error.isVersionConflict) {
    return { errors: {}, conflict: true };
  }
  if (error.status === 422 && error.fieldErrors.length > 0) {
    return { errors: authProfileErrors(error.fieldErrors, draft), conflict: false };
  }
  const message = `${error.detail ?? error.message}${
    error.requestId === undefined ? "" : ` (request id ${error.requestId})`
  }`;
  // A plain 409 is a taken name or, on an update, allowed hosts that would leave out a host an
  // endpoint uses. The code does not say which, so only a create's (which can only be the name)
  // is placed on the name field; an update's is shown in the server's words above the form.
  const path = creating && error.status === 409 && error.code === "conflict" ? "name" : FORM;
  return { errors: addError({}, path, message), conflict: false };
}
