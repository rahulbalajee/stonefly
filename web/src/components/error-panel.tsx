import { CircleAlert, RotateCw } from "lucide-react";
import { ApiError } from "@/api/client";
import { Button } from "./ui/button";

interface ErrorPanelProps {
  title: string;
  error: unknown;
  onRetry?: () => void;
}

/**
 * Shows a failed request plainly: what failed, the server's explanation, and the request id
 * to search the logs for.
 */
export function ErrorPanel({ title, error, onRetry }: ErrorPanelProps) {
  const apiError = error instanceof ApiError ? error : undefined;
  const message =
    apiError?.detail ?? (error instanceof Error ? error.message : "Something went wrong.");
  return (
    <div
      role="alert"
      className="flex items-start gap-3 rounded-md border border-danger/40 border-l-4 border-l-danger bg-tint-down p-4"
    >
      <CircleAlert className="mt-0.5 size-5 shrink-0 text-danger" aria-hidden="true" />
      <div className="flex min-w-0 flex-1 flex-col gap-1">
        <p className="font-semibold">{title}</p>
        <p className="text-sm text-muted">{message}</p>
        {apiError?.requestId !== undefined && (
          <p className="font-mono text-xs text-muted">Request id {apiError.requestId}</p>
        )}
      </div>
      {onRetry !== undefined && (
        <Button size="sm" onClick={onRetry}>
          <RotateCw aria-hidden="true" />
          Retry
        </Button>
      )}
    </div>
  );
}
