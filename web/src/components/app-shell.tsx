import { Link, useLocation } from "@tanstack/react-router";
import { LayoutDashboard, type LucideIcon, Settings } from "lucide-react";
import type { ReactNode } from "react";
import { useMe } from "@/api/queries";
import { cn } from "@/lib/utils";
import { DisplayMenu } from "./display-menu";
import { ErrorPanel } from "./error-panel";
import { HeaderLiveIndicator } from "./live-status";
import { UserBadge } from "./user-badge";

interface NavItem {
  to: "/" | "/settings";
  label: string;
  icon: LucideIcon;
  /** A section entry stays current on every page below it. */
  section: boolean;
}

/** One entry per page or section. Each gets a route file under src/routes. */
const NAV: readonly NavItem[] = [
  { to: "/", label: "Overview", icon: LayoutDashboard, section: false },
  { to: "/settings", label: "Settings", icon: Settings, section: true },
];

function Wordmark() {
  return (
    <Link to="/" className="flex items-center gap-2 rounded-md font-semibold tracking-tight">
      <img src="/favicon.svg" alt="" className="size-7" />
      <span>Stonefly</span>
    </Link>
  );
}

/**
 * Every page needs the signed-in user (permissions decide which controls show), so a failure
 * to load it is explained here, above whatever page is open.
 */
function AccountError() {
  const me = useMe();
  if (!me.isError) {
    return null;
  }
  return (
    <div className="mb-6">
      <ErrorPanel
        title="Could not load your account"
        error={me.error}
        onRetry={() => void me.refetch()}
      />
    </div>
  );
}

/**
 * The router marks only the exact page as current (`aria-current="page"`). A section entry is
 * current on every page below it too, as `aria-current="true"`: it is where the operator is,
 * not the page itself.
 */
function MainNav() {
  const pathname = useLocation({ select: (location) => location.pathname });
  return (
    <nav aria-label="Main" className="flex flex-wrap items-center gap-1">
      {NAV.map(({ to, label, icon: Icon, section }) => {
        const inSection = section && pathname.startsWith(`${to}/`);
        return (
          <Link
            key={to}
            to={to}
            className={cn(
              "flex h-9 items-center gap-2 rounded-md px-3 text-sm text-muted hover:bg-surface-raised hover:text-foreground",
              inSection && "bg-surface-raised font-medium text-foreground",
            )}
            activeProps={{ className: "bg-surface-raised text-foreground font-medium" }}
            activeOptions={{ exact: true }}
            {...(inSection ? { "aria-current": "true" as const } : {})}
          >
            <Icon className="size-4" aria-hidden="true" />
            {label}
          </Link>
        );
      })}
    </nav>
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
      <header className="sticky top-0 z-40 flex min-h-14 flex-wrap items-center gap-x-4 gap-y-2 border-b border-line bg-surface/95 px-4 py-2 backdrop-blur">
        <Wordmark />
        <MainNav />
        <div className="ml-auto flex items-center gap-2">
          <HeaderLiveIndicator />
          <DisplayMenu />
          <UserBadge />
        </div>
      </header>
      <main id="main" tabIndex={-1} className="mx-auto w-full max-w-7xl flex-1 px-4 py-6 sm:px-6">
        <AccountError />
        {children}
      </main>
    </div>
  );
}
