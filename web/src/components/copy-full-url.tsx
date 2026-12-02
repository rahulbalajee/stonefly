import { useMutation } from "@tanstack/react-query";
import { Copy } from "lucide-react";
import { useState } from "react";
import { ApiError, unwrap } from "@/api/client";
import { useApiClient } from "@/api/context";
import { Button } from "./ui/button";

/** What the server's redaction puts where a secret was. */
const REDACTED = "REDACTED";

/** The browser would not let the page write to the clipboard. */
class ClipboardRefused extends Error {}

/**
 * Starts writing `text` to the clipboard now, while the click is handled, though the text may
 * still be on its way from the server: Safari lets a page write only then, and refuses a write
 * made after an awaited request. `ClipboardItem` takes the text as a promise; a browser without
 * it gets `writeText` once the text is in, which such a browser may refuse.
 */
function startWrite(text: Promise<string>): Promise<void> {
  try {
    if (typeof ClipboardItem === "function") {
      const blob = text.then((whole) => new Blob([whole], { type: "text/plain" }));
      // A text that never came is reported by `toClipboard`; the item's copy of that failure
      // is not one more.
      blob.catch(() => undefined);
      return navigator.clipboard.write([new ClipboardItem({ "text/plain": blob })]);
    }
    return text.then((whole) => navigator.clipboard.writeText(whole));
  } catch (error) {
    return Promise.reject(error);
  }
}

/**
 * Copies `text` to the clipboard, the write started at once (`startWrite`). A text that never
 * came (the server refused to fill it) fails as that; only a text that came and was not
 * written is the browser's refusal.
 */
async function toClipboard(text: Promise<string>): Promise<void> {
  const [came, written] = await Promise.allSettled([text, startWrite(text)]);
  if (came.status === "rejected") throw came.reason;
  if (written.status === "rejected") throw new ClipboardRefused();
}

function notCopied(error: unknown): string {
  if (error instanceof ClipboardRefused) {
    return "Not copied: this browser did not let the page write to the clipboard.";
  }
  // A refusal names the part of the URL it could not fill by position, never by its text.
  const refused =
    error instanceof ApiError ? error.fieldErrors.find((e) => e.field === "url") : undefined;
  if (refused !== undefined) return `Not copied: this URL ${refused.reason.replace(/\.$/, "")}.`;
  const message = error instanceof Error ? error.message : "it failed";
  return `Not copied: ${message.replace(/\.$/, "")}.`;
}

/**
 * What a copy says. A URL the server filled took its hidden pieces from the endpoint's URL,
 * and the check behind the fill (ADR 0016) cannot tell a token this request had of its own
 * from the endpoint's when both are hidden alike, so the copy says where its pieces came from.
 */
const COPIED = "Copied the full URL to the clipboard.";
const FILLED = `${COPIED} Its hidden pieces came from the endpoint's URL, so if this request had a token of its own, the copy has the endpoint's instead.`;

/**
 * "Copy full URL" for one request of an endpoint's request log. The log keeps URLs redacted
 * (owner decision 20); the server fills each hidden piece back from the endpoint's own URL
 * when asked, and the result goes straight to the clipboard. It is never shown and never
 * kept: not in state, not in the query cache (the mutation returns only whether the server
 * filled it). A URL with nothing redacted is already whole, so it is copied as it is.
 */
export function CopyFullUrl({ endpointId, url }: { endpointId: string; url: string }) {
  const api = useApiClient();
  // Each copy is said once: the region stays, its words are keyed by copy.
  const [said, setSaid] = useState({ copies: 0, filled: false });
  // The copy starts in the click (`startWrite`); the mutation only follows it, so it must not
  // wait for the browser to say it is online.
  const copy = useMutation({
    mutationFn: (started: Promise<boolean>) => started,
    onSuccess: (filled) => setSaid(({ copies }) => ({ copies: copies + 1, filled })),
    onError: () => setSaid({ copies: 0, filled: false }),
    gcTime: 0,
    networkMode: "always",
  });
  /** Copies the URL, or the server's fill of it; whether the server filled it. */
  const start = async (): Promise<boolean> => {
    if (!url.includes(REDACTED)) {
      await toClipboard(Promise.resolve(url));
      return false;
    }
    const filled = api
      .POST("/api/v1/endpoints/{id}/full-url", {
        params: { path: { id: endpointId } },
        body: { url },
      })
      .then((answer) => unwrap(answer).url);
    await toClipboard(filled);
    return true;
  };
  return (
    <span className="inline-flex flex-wrap items-center gap-2">
      <Button
        size="sm"
        variant="outline"
        disabled={copy.isPending}
        onClick={() => copy.mutate(start())}
      >
        <Copy aria-hidden="true" />
        Copy full URL
      </Button>
      <span role="status" className="text-xs text-muted">
        {said.copies > 0 && <span key={said.copies}>{said.filled ? FILLED : COPIED}</span>}
      </span>
      {copy.isError && (
        <span role="alert" className="text-xs text-danger">
          {notCopied(copy.error)}
        </span>
      )}
    </span>
  );
}
