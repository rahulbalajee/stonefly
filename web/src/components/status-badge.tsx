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

/**
 * A status drawn as a pill: its tint behind, its colour around. Unknown's edge is dashed, so
 * the pill's shape, not only its colour, sets it apart from a verdict.
 */
const STATUS_PILL: Readonly<Record<Status, string>> = {
  up: "border-status-up bg-tint-up",
  degraded: "border-status-degraded bg-tint-degraded",
  down: "border-status-down bg-tint-down",
  unknown: "border-dashed border-status-unknown bg-tint-unknown",
};

/** The same pill while not live: no status colour or tint, the shape kept. */
const NOT_LIVE_PILL: Readonly<Record<Status, string>> = {
  up: "border-stale",
  degraded: "border-stale",
  down: "border-stale",
  unknown: "border-dashed border-stale",
};

/**
 * A status's icon. Inside a region that is not live (`<NotLive>`) it loses its colour for the
 * `stale` grey: quieter than any live mark, so it never reads as current, and still 3:1 on
 * every surface (styles.test.ts). Fading it with opacity took most marks under 3:1.
 */
export function StatusIcon({ status, className }: { status: Status; className?: string }) {
  const notLive = useNotLiveAsOf() !== undefined;
  const Icon = STATUS_ICON[status];
  return (
    <Icon
      aria-hidden="true"
      className={cn("size-4 shrink-0", notLive ? "text-stale" : STATUS_TEXT[status], className)}
    />
  );
}

/**
 * A status as its icon and word, or as a pill (`pill`) where it heads a card. Inside a region
 * that is not live (`<NotLive>`) it is dimmed in the not-live tokens (the icon and edge in
 * `stale`, the word in `muted`) and says, in words, the moment it is known as of.
 */
export function StatusBadge({
  status,
  className,
  pill = false,
}: {
  status: Status;
  className?: string;
  pill?: boolean;
}) {
  const asOf = useNotLiveAsOf();
  const badge = (
    <span
      className={cn(
        "inline-flex items-center gap-1.5 font-semibold whitespace-nowrap",
        pill && [
          "rounded-full border px-2.5 py-0.5 text-sm",
          asOf === undefined ? STATUS_PILL[status] : NOT_LIVE_PILL[status],
        ],
        asOf !== undefined && "text-muted",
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
