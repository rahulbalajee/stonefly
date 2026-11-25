/** Dates in the operator's locale and time zone, as the API sends RFC 3339 in UTC. */
const DATE_TIME = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const TIME = new Intl.DateTimeFormat(undefined, { timeStyle: "medium" });
// timeStyle "short", like the other two, so a strip's minute reads "1:26 PM" beside "6:04:46 PM"
// rather than "01:26 PM".
const SHORT_TIME = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });

export function formatDateTime(iso: string): string {
  const date = new Date(iso);
  return Number.isNaN(date.getTime()) ? iso : DATE_TIME.format(date);
}

/** A time of day with seconds, for what moves within a minute. */
export function formatTime(at: string | number): string {
  const date = new Date(at);
  return Number.isNaN(date.getTime()) ? String(at) : TIME.format(date);
}

/** Hours and minutes, for the minute cells of a strip. */
export function formatShortTime(at: string | number): string {
  const date = new Date(at);
  return Number.isNaN(date.getTime()) ? String(at) : SHORT_TIME.format(date);
}

/** A duration in milliseconds, to a precision an operator reads at a glance. */
export function formatMs(ms: number): string {
  if (!Number.isFinite(ms)) return "";
  const abs = Math.abs(ms);
  if (abs < 1_000) return `${Math.round(ms)} ms`;
  if (abs < 60_000) return `${(ms / 1_000).toFixed(1)} s`;
  const minutes = Math.floor(abs / 60_000);
  const seconds = Math.round((abs % 60_000) / 1_000);
  return `${ms < 0 ? "-" : ""}${minutes} min${seconds === 0 ? "" : ` ${seconds} s`}`;
}

/** A byte count in the unit that keeps it short. */
export function formatBytes(bytes: number): string {
  if (bytes < 1_024) return `${bytes} B`;
  if (bytes < 1_048_576) return `${(bytes / 1_024).toFixed(1)} KiB`;
  return `${(bytes / 1_048_576).toFixed(1)} MiB`;
}

/** A ratio such as download time over segment duration. */
export function formatRatio(ratio: number): string {
  return `${ratio.toFixed(2)}x`;
}
