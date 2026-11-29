import type { Role } from "@/api/client";
import { useMe } from "@/api/queries";
import { Skeleton } from "./ui/skeleton";

const ROLE_LABELS: Record<Role, string> = {
  viewer: "Viewer",
  operator: "Operator",
  admin: "Admin",
};

function initials(name: string): string {
  const parts = name.trim().split(/\s+/).filter(Boolean);
  const first = parts[0]?.[0] ?? "?";
  const last = parts.length > 1 ? (parts.at(-1)?.[0] ?? "") : "";
  return (first + last).toUpperCase();
}

/** The signed-in user in the header. Errors are shown on the page, not here. */
export function UserBadge() {
  const me = useMe();
  if (me.isPending) {
    return <Skeleton className="h-9 w-36" />;
  }
  if (me.isError) {
    return null;
  }
  const { display_name: name, email, role } = me.data;
  return (
    <div className="flex min-w-0 items-center gap-2.5" title={email}>
      <span
        aria-hidden="true"
        className="flex size-8 shrink-0 items-center justify-center rounded-full bg-accent text-xs font-bold text-accent-foreground"
      >
        {initials(name)}
      </span>
      <span className="hidden min-w-0 flex-col leading-tight sm:flex">
        <span className="truncate text-sm font-semibold" data-testid="user-name">
          {name}
        </span>
        <span className="text-xs text-muted">{ROLE_LABELS[role]}</span>
      </span>
    </div>
  );
}
