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

async function toClipboard(text: string): Promise<void> {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    throw new ClipboardRefused();
  }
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
  const copy = useMutation({
    mutationFn: async (): Promise<boolean> => {
      if (!url.includes(REDACTED)) {
        await toClipboard(url);
        return false;
      }
      const filled = unwrap(
        await api.POST("/api/v1/endpoints/{id}/full-url", {
          params: { path: { id: endpointId } },
          body: { url },
        }),
      );
      await toClipboard(filled.url);
      return true;
    },
    onSuccess: (filled) => setSaid(({ copies }) => ({ copies: copies + 1, filled })),
    onError: () => setSaid({ copies: 0, filled: false }),
    gcTime: 0,
  });
  return (
    <span className="inline-flex flex-wrap items-center gap-2">
      <Button size="sm" variant="outline" disabled={copy.isPending} onClick={() => copy.mutate()}>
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
