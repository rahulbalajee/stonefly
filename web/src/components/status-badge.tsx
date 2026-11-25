import {
  CircleCheck,
  CircleQuestionMark,
  CircleX,
  type LucideIcon,
  TriangleAlert,
} from "lucide-react";
import type { Status } from "@/api/client";
import { formatTime } from "@/lib/format";
import { cn } from "@/lib/utils";
import { useNotLiveAsOf } from "./not-live";

export const STATUS_WORD: Readonly<Record<Status, string>> = {
  up: "Up",
  degraded: "Degraded",
  down: "Down",
  unknown: "Unknown",
};

/** Each status has its own shape as well as its colour, so colour is never the only sign. */
export const STATUS_ICON: Readonly<Record<Status, LucideIcon>> = {
  up: CircleCheck,
  degraded: TriangleAlert,
  down: CircleX,
  unknown: CircleQuestionMark,
};

export const STATUS_TEXT: Readonly<Record<Status, string>> = {
  up: "text-status-up",
  degraded: "text-status-degraded",
  down: "text-status-down",
  unknown: "text-status-unknown",
};

export const STATUS_FILL: Readonly<Record<Status, string>> = {
  up: "bg-status-up",
  degraded: "bg-status-degraded",
  down: "bg-status-down",
  unknown: "bg-status-unknown",
};

export function StatusIcon({ status, className }: { status: Status; className?: string }) {
  const Icon = STATUS_ICON[status];
  return (
    <Icon aria-hidden="true" className={cn("size-4 shrink-0", STATUS_TEXT[status], className)} />
  );
}

/**
 * A status as its icon and word. Inside a region that is not live (`<NotLive>`) it is dimmed
 * and says, in words, the moment it is known as of.
 */
export function StatusBadge({ status, className }: { status: Status; className?: string }) {
  const asOf = useNotLiveAsOf();
  const badge = (
    <span
      className={cn(
        "inline-flex items-center gap-1.5 font-medium whitespace-nowrap",
        asOf !== undefined && "opacity-60 grayscale",
        className,
      )}
    >
      <StatusIcon status={status} />
      {STATUS_WORD[status]}
    </span>
  );
  if (asOf === undefined) return badge;
  return (
    <span data-not-live="" className="inline-flex flex-col items-start gap-0.5">
      {badge}
      <span className="text-xs font-normal whitespace-nowrap text-muted">
        as of {formatTime(asOf)}
      </span>
    </span>
  );
}
