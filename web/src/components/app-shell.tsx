import { Link } from "@tanstack/react-router";
import { LayoutDashboard, type LucideIcon } from "lucide-react";
import type { ReactNode } from "react";
import { DisplayMenu } from "./display-menu";
import { UserBadge } from "./user-badge";

interface NavItem {
  to: "/";
  label: string;
  icon: LucideIcon;
}

/** One entry per page. New pages are added here and get a route file under src/routes. */
const NAV: readonly NavItem[] = [{ to: "/", label: "Overview", icon: LayoutDashboard }];

function Wordmark() {
  return (
    <Link to="/" className="flex items-center gap-2 rounded-md font-semibold tracking-tight">
      <img src="/favicon.svg" alt="" className="size-7" />
      <span>Stonefly</span>
    </Link>
  );
}

export function AppShell({ children }: { children: ReactNode }) {
  return (
    <div className="flex min-h-dvh flex-col">
      <a
        href="#main"
        className="sr-only z-50 rounded-md bg-surface px-3 py-2 focus:not-sr-only focus:fixed focus:top-2 focus:left-2"
      >
        Skip to content
      </a>
      <header className="sticky top-0 z-40 flex h-14 items-center gap-4 border-b border-line bg-surface/95 px-4 backdrop-blur">
        <Wordmark />
        <nav aria-label="Main" className="flex items-center gap-1">
          {NAV.map(({ to, label, icon: Icon }) => (
            <Link
              key={to}
              to={to}
              className="flex h-9 items-center gap-2 rounded-md px-3 text-sm text-muted hover:bg-surface-raised hover:text-foreground"
              activeProps={{
                className: "bg-surface-raised text-foreground font-medium",
                "aria-current": "page",
              }}
              activeOptions={{ exact: true }}
            >
              <Icon className="size-4" aria-hidden="true" />
              {label}
            </Link>
          ))}
        </nav>
        <div className="ml-auto flex items-center gap-2">
          <DisplayMenu />
          <UserBadge />
        </div>
      </header>
      <main id="main" tabIndex={-1} className="mx-auto w-full max-w-7xl flex-1 px-4 py-6 sm:px-6">
        {children}
      </main>
    </div>
  );
}
