import { createLink, Link, useLocation } from "@tanstack/react-router";
import { LayoutDashboard, type LucideIcon, Radio, Settings } from "lucide-react";
import { type ComponentProps, type ReactNode, type RefObject, useEffect, useRef } from "react";
import { useMe } from "@/api/queries";
import { DisplayMenu } from "./display-menu";
import { ErrorPanel } from "./error-panel";
import { HeaderLiveIndicator } from "./live-status";
import { UserBadge } from "./user-badge";

interface NavItem {
  to: "/" | "/settings";
  /** Where on the page the entry opens, when it is a part of a page. */
  hash?: string;
  label: string;
  icon: LucideIcon;
  /** The section's pages: the entry is current on each of them. */
  section?: string;
}

/**
 * One entry per page or section that exists; Incidents and Alerting join with their screens.
 * Streams has no list page of its own yet: it opens the overview's list of streams, and is the
 * section of every stream's own pages.
 */
const NAV: readonly NavItem[] = [
  { to: "/", label: "Overview", icon: LayoutDashboard },
  { to: "/", hash: "streams", label: "Streams", icon: Radio, section: "/streams/" },
  { to: "/settings", label: "Settings", icon: Settings, section: "/settings/" },
];

function Wordmark() {
  return (
    <Link
      to="/"
      className="flex items-center gap-2.5 rounded-md text-lg font-bold tracking-tight @min-[76rem]/shell:px-2"
    >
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
 * The anchor of a navigation entry. The router marks every link whose address matches as the
 * page (`aria-current="page"`); an entry that opens a part of a page (`partOfPage`: Streams
 * opens the overview's list) would claim the page on `/#streams` beside Overview. The page
 * there is the overview, so such an entry drops that mark and is current only as a section.
 */
function NavAnchor({
  partOfPage = false,
  "aria-current": current,
  ...props
}: ComponentProps<"a"> & { partOfPage?: boolean }) {
  return <a {...props} aria-current={partOfPage && current === "page" ? undefined : current} />;
}

const NavLink = createLink(NavAnchor);

/**
 * The router marks only the exact page as current (`aria-current="page"`). A section entry is
 * current on every page below it too, as `aria-current="true"`: it is where the operator is,
 * not the page itself. Current reads in weight and a raised surface as well as the icon's
 * colour. One entry at most is current.
 */
function MainNav() {
  const pathname = useLocation({ select: (location) => location.pathname });
  return (
    <nav
      aria-label="Main"
      className="order-1 flex-1 @min-[76rem]/shell:order-none @min-[76rem]/shell:flex-none"
    >
      <ul className="flex flex-wrap items-center gap-1 @min-[76rem]/shell:flex-col @min-[76rem]/shell:items-stretch @min-[76rem]/shell:gap-0.5">
        {NAV.map(({ to, hash, label, icon: Icon, section }) => {
          const inSection = section !== undefined && pathname.startsWith(section);
          return (
            <li key={label}>
              <NavLink
                to={to}
                {...(hash === undefined ? {} : { hash, partOfPage: true })}
                className="group flex h-9 items-center gap-2.5 rounded-md px-2.5 text-sm font-medium text-foreground hover:bg-surface-raised aria-[current]:bg-surface aria-[current]:font-semibold aria-[current]:shadow-card"
                activeOptions={{ exact: true }}
                {...(inSection ? { "aria-current": "true" as const } : {})}
              >
                <Icon
                  className="size-4 shrink-0 text-muted group-aria-[current]:text-accent"
                  aria-hidden="true"
                />
                {label}
              </NavLink>
            </li>
          );
        })}
      </ul>
    </nav>
  );
}

/**
 * While the header is a bar across the top, the page keeps that much clear above anything it
 * scrolls into view (`scroll-padding-top`): focus moved by Shift+Tab or the skip link, and an
 * anchor such as `/#streams`. Without it the browser brings the target in at the very top,
 * under the bar. The bar's height is measured, since it wraps onto more rows in a narrow
 * window; the sidebar covers nothing, so it sets none.
 */
function useClearOfTopBar(header: RefObject<HTMLElement | null>) {
  useEffect(() => {
    const bar = header.current;
    if (bar === null) return;
    const root = document.documentElement;
    const update = () => {
      const box = bar.getBoundingClientRect();
      const across = box.width >= root.clientWidth - 1;
      root.style.scrollPaddingTop = across ? `${Math.ceil(box.height)}px` : "";
    };
    update();
    // The bar changes size when it folds, unfolds, wraps or the window is resized.
    const observer = new ResizeObserver(update);
    observer.observe(bar);
    return () => {
      observer.disconnect();
      root.style.scrollPaddingTop = "";
    };
  }, [header]);
}

/**
 * The shell is one layout that folds. Where the window is at least 76rem wide (in the reader's
 * own rem, so the largest text size counts), the header is a sidebar the height of the window;
 * narrower, or at the largest text on a laptop, it is a bar across the top, so tables keep
 * their width and every label stays in words. Both stick while the page scrolls, so the live
 * state in them is always in view.
 */
export function AppShell({ children }: { children: ReactNode }) {
  const header = useRef<HTMLElement>(null);
  useClearOfTopBar(header);
  return (
    <div className="@container/shell">
      <a
        href="#main"
        className="sr-only z-50 rounded-md bg-surface px-3 py-2 font-semibold focus:not-sr-only focus:fixed focus:top-2 focus:left-2"
      >
        Skip to content
      </a>
      <div className="flex min-h-dvh flex-col @min-[76rem]/shell:grid @min-[76rem]/shell:grid-cols-[var(--spacing-sidebar)_minmax(0,1fr)]">
        {/* The sidebar's column runs the page's height; the header in it sticks to the window. */}
        <div className="contents @min-[76rem]/shell:block @min-[76rem]/shell:border-r @min-[76rem]/shell:border-line @min-[76rem]/shell:bg-sidebar">
          <header
            ref={header}
            className="sticky top-0 z-40 flex flex-wrap items-center gap-x-4 gap-y-2 border-b border-line bg-sidebar px-4 py-2 @min-[76rem]/shell:h-dvh @min-[76rem]/shell:flex-col @min-[76rem]/shell:flex-nowrap @min-[76rem]/shell:items-stretch @min-[76rem]/shell:gap-5 @min-[76rem]/shell:overflow-y-auto @min-[76rem]/shell:border-b-0 @min-[76rem]/shell:px-3 @min-[76rem]/shell:py-5"
          >
            <Wordmark />
            <div className="order-2 empty:hidden @min-[76rem]/shell:order-none @min-[76rem]/shell:px-1">
              <HeaderLiveIndicator />
            </div>
            <MainNav />
            <div className="order-3 flex items-center gap-2 @min-[76rem]/shell:order-none @min-[76rem]/shell:mt-auto @min-[76rem]/shell:justify-between @min-[76rem]/shell:border-t @min-[76rem]/shell:border-line @min-[76rem]/shell:px-1 @min-[76rem]/shell:pt-4">
              <UserBadge />
              <DisplayMenu container={header} />
            </div>
          </header>
        </div>
        <main
          id="main"
          tabIndex={-1}
          className="mx-auto w-full max-w-page min-w-0 flex-1 px-4 py-6 sm:px-6 @min-[76rem]/shell:px-8 @min-[76rem]/shell:py-8"
        >
          <AccountError />
          {children}
        </main>
      </div>
    </div>
  );
}
