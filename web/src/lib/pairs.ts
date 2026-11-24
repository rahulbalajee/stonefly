/**
 * Name and value rows, the editing form of a JSON object: labels, and the headers, query
 * parameters and cookies of a credential. Rows keep the operator's order and allow a blank or
 * repeated row while typing; a JSON object would reorder or merge them.
 */

export interface PairRow {
  /** Stable identity for React and for routing errors to the row. Never sent. */
  key: string;
  name: string;
  value: string;
}

let lastKey = 0;

/** A key unique in this page's lifetime. Not random: rows only need to differ from each other. */
export function newKey(prefix = "row"): string {
  lastKey += 1;
  return `${prefix}-${lastKey}`;
}

export function newRow(name = "", value = ""): PairRow {
  return { key: newKey(), name, value };
}

export function rowsFromRecord(record: Readonly<Record<string, string>>): PairRow[] {
  return Object.entries(record).map(([name, value]) => newRow(name, value));
}

/** A row the operator left empty: never sent and never an error. */
export function isBlankRow(row: PairRow): boolean {
  return row.name.trim() === "" && row.value === "";
}

/**
 * The object to send. Names are trimmed (the server trims them too); values are sent as typed
 * because a credential value may legitimately end in a space. Blank rows are skipped.
 */
export function recordFromRows(rows: readonly PairRow[]): Record<string, string> {
  const record: Record<string, string> = {};
  for (const row of rows) {
    if (!isBlankRow(row)) {
      record[row.name.trim()] = row.value;
    }
  }
  return record;
}

/**
 * Rows whose name repeats an earlier row's, mapped to the 1-based position of that earlier row.
 * Sending them would silently keep only the last value, so the form refuses them first.
 */
export function duplicateRows(
  rows: readonly PairRow[],
  { ignoreCase }: { ignoreCase: boolean },
): Map<string, number> {
  const firstSeen = new Map<string, number>();
  const duplicates = new Map<string, number>();
  rows.forEach((row, index) => {
    const trimmed = row.name.trim();
    if (trimmed === "") {
      return;
    }
    const name = ignoreCase ? trimmed.toLowerCase() : trimmed;
    const first = firstSeen.get(name);
    if (first === undefined) {
      firstSeen.set(name, index + 1);
    } else {
      duplicates.set(row.key, first);
    }
  });
  return duplicates;
}

export function sameRecord(
  a: Readonly<Record<string, string>>,
  b: Readonly<Record<string, string>>,
): boolean {
  const keys = Object.keys(a);
  return (
    keys.length === Object.keys(b).length &&
    keys.every((key) => Object.hasOwn(b, key) && a[key] === b[key])
  );
}
