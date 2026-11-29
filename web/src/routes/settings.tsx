import { createFileRoute, Link, Outlet, useLocation } from "@tanstack/react-router";
import type { Permission } from "@/api/client";
import { useMe } from "@/api/queries";
import { PageHeader } from "@/components/page-header";
import { cn } from "@/lib/utils";

export const Route = createFileRoute("/settings")({
  component: SettingsLayout,
});

/** One entry per settings page, shown to those who may read it. */
const SETTINGS_NAV: readonly {
  to: "/settings/auth-profiles" | "/settings/agents";
  label: string;
  permission: Permission;
}[] = [
  { to: "/settings/auth-profiles", label: "Auth profiles", permission: "auth_profiles:read" },
  { to: "/settings/agents", label: "Agents", permission: "agents:read" },
];

function SettingsLayout() {
  const pathname = useLocation({ select: (location) => location.pathname });
  const me = useMe();
  // Until the user is known every entry shows, so the bar does not jump; the pages say when
  // a permission is missing.
  const entries = SETTINGS_NAV.filter(
    (entry) => me.data === undefined || me.data.permissions.includes(entry.permission),
  );
  return (
    <div className="flex flex-col gap-6">
      <PageHeader title="Settings" />
      <nav aria-label="Settings" className="-mt-2 flex flex-wrap gap-1 border-b border-line">
        {entries.map(({ to, label }) => {
          // Current on the list and on every page below it (add, edit).
          const current = pathname === to || pathname.startsWith(`${to}/`);
          return (
            <Link
              key={to}
              to={to}
              className={cn(
                "-mb-px border-b-2 border-transparent px-3 py-2 text-sm font-medium text-muted hover:text-foreground",
                current && "border-accent font-semibold text-foreground",
              )}
              activeOptions={{ exact: true }}
              {...(current && pathname !== to ? { "aria-current": "true" as const } : {})}
            >
              {label}
            </Link>
          );
        })}
      </nav>
      <Outlet />
    </div>
  );
}
