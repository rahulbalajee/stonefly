/**
 * Errors shown on a form, keyed by a path the form owns (`name`, `endpoints.<key>.url`).
 *
 * Client checks and server problem documents both end up here, so a field shows its errors
 * the same way whichever side found them, and the error summary lists them in one place.
 */

export type FormErrors = Readonly<Record<string, readonly string[]>>;

/** Errors that belong to no single field: shown in the summary only. */
export const FORM = "form";

export function addError(errors: FormErrors, path: string, message: string): FormErrors {
  const current = errors[path] ?? [];
  if (current.includes(message)) {
    return errors;
  }
  return { ...errors, [path]: [...current, message] };
}

export function errorsFor(errors: FormErrors, path: string): readonly string[] {
  return errors[path] ?? [];
}

export function hasErrors(errors: FormErrors): boolean {
  return Object.values(errors).some((messages) => messages.length > 0);
}

/** Whether `path` or anything inside it (`path.` and more) has an error. */
export function hasErrorsUnder(errors: FormErrors, path: string): boolean {
  return Object.entries(errors).some(
    ([key, messages]) => messages.length > 0 && (key === path || key.startsWith(`${path}.`)),
  );
}

/** Every error as `[path, message]`, in the order they were added. */
export function errorEntries(errors: FormErrors): [string, string][] {
  return Object.entries(errors).flatMap(([path, messages]) =>
    messages.map((message): [string, string] => [path, message]),
  );
}

/**
 * The API names an entry of a list by its 1-based position at the start of the reason
 * (`endpoint 2: ...`, `header 1: ...`), never by its name, because a name may be a pasted
 * secret. Returns the position and the rest of the reason, or undefined when the reason does
 * not start with one of `nouns` and a position.
 */
export function splitPosition(
  reason: string,
  nouns: readonly string[],
): { position: number; reason: string } | undefined {
  for (const noun of nouns) {
    const prefix = `${noun} `;
    if (!reason.startsWith(prefix)) {
      continue;
    }
    const match = /^(\d+): ([\s\S]*)$/.exec(reason.slice(prefix.length));
    const position = Number(match?.[1]);
    if (match !== null && Number.isSafeInteger(position) && position > 0) {
      return { position, reason: match[2] ?? "" };
    }
  }
  return undefined;
}
