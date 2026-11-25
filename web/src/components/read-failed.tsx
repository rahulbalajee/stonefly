import { CircleAlert } from "lucide-react";
import { formatTime } from "@/lib/format";

/**
 * A read in the background failed while what an earlier read brought is still shown. The page
 * keeps showing it and says as of when, rather than freezing without a word (strips, lag and
 * speed would stand still) or swapping everything for an error panel over one failed read.
 * Statuses still move with live events; what only reads bring is as of `readAt`.
 *
 * Plain text, not a live region: the page's live state has its own banner, and a read that
 * fails every 30 seconds must not be read out each time.
 */
export function ReadFailed({
  subject,
  shown,
  error,
  readAt,
}: {
  /** What could not be read, as the start of a sentence: "The streams". */
  subject: string;
  /** What is shown from the last read, as a sentence's subject: "The checks below are". */
  shown: string;
  error: unknown;
  /** When what is shown was read: RFC 3339 from the server, or this machine's ms. */
  readAt: string | number;
}) {
  // An ApiError's message is the server's detail, or its title, or the status.
  const message = error instanceof Error ? error.message : "it failed";
  return (
    <p className="flex items-start gap-2 text-sm">
      <CircleAlert className="mt-0.5 size-4 shrink-0 text-status-degraded" aria-hidden="true" />
      <span>
        {subject} could not be read again: {message.replace(/\.$/, "")}. {shown} as read at{" "}
        {formatTime(readAt)}.
      </span>
    </p>
  );
}
