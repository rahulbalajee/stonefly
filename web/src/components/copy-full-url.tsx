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
 * "Copy full URL" for one request of an endpoint's request log. The log keeps URLs redacted
 * (owner decision 20); the server fills each hidden piece back from the endpoint's own URL
 * when asked, and the result goes straight to the clipboard. It is never shown and never
 * kept: not in state, not in the query cache (the mutation returns nothing). A URL with
 * nothing redacted is already whole, so it is copied as it is.
 */
export function CopyFullUrl({ endpointId, url }: { endpointId: string; url: string }) {
  const api = useApiClient();
  // Each copy is said once: the region stays, its words are keyed by copy.
  const [copies, setCopies] = useState(0);
  const copy = useMutation({
    mutationFn: async () => {
      if (!url.includes(REDACTED)) {
        await toClipboard(url);
        return;
      }
      const filled = unwrap(
        await api.POST("/api/v1/endpoints/{id}/full-url", {
          params: { path: { id: endpointId } },
          body: { url },
        }),
      );
      await toClipboard(filled.url);
    },
    onSuccess: () => setCopies((count) => count + 1),
    onError: () => setCopies(0),
    gcTime: 0,
  });
  return (
    <span className="inline-flex flex-wrap items-center gap-2">
      <Button size="sm" variant="outline" disabled={copy.isPending} onClick={() => copy.mutate()}>
        <Copy aria-hidden="true" />
        Copy full URL
      </Button>
      <span role="status" className="text-xs text-muted">
        {copies > 0 && <span key={copies}>Copied the full URL to the clipboard.</span>}
      </span>
      {copy.isError && (
        <span role="alert" className="text-xs text-danger">
          {notCopied(copy.error)}
        </span>
      )}
    </span>
  );
}
