import { createFileRoute, Link, Outlet, useLocation } from "@tanstack/react-router";
import { PageHeader } from "@/components/page-header";
import { cn } from "@/lib/utils";

export const Route = createFileRoute("/settings")({
  component: SettingsLayout,
});

/** One entry per settings page. PR 1.6b adds Agents (region, last poll, streams, clock offset). */
const SETTINGS_NAV = [{ to: "/settings/auth-profiles", label: "Auth profiles" }] as const;

function SettingsLayout() {
  const pathname = useLocation({ select: (location) => location.pathname });
  return (
    <div className="flex flex-col gap-6">
      <PageHeader title="Settings" />
      <nav aria-label="Settings" className="flex flex-wrap gap-1 border-b border-line">
        {SETTINGS_NAV.map(({ to, label }) => {
          // Current on the list and on every page below it (add, edit).
          const current = pathname === to || pathname.startsWith(`${to}/`);
          return (
            <Link
              key={to}
              to={to}
              className={cn(
                "-mb-px border-b-2 border-transparent px-3 py-2 text-sm text-muted hover:text-foreground",
                current && "border-accent font-medium text-foreground",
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
