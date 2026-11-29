import type { ReactNode } from "react";

interface PageHeaderProps {
  title: ReactNode;
  description?: ReactNode;
  /** Buttons for the page, at the end of the header row. */
  actions?: ReactNode;
  /** Where this page sits, outermost first, as `<Crumb>` items; the page is not repeated. */
  breadcrumb?: ReactNode;
  /** h2 for a page inside a section that has its own h1 (Settings). */
  level?: "h1" | "h2";
}

/**
 * The heading row of a page: where it sits, its title, and what can be done from it. The
 * title is the largest text on the page, so the page reads from it down.
 */
export function PageHeader({
  title,
  description,
  actions,
  breadcrumb,
  level = "h1",
}: PageHeaderProps) {
  const Heading = level;
  return (
    <div className="flex flex-col gap-1.5">
      {breadcrumb !== undefined && (
        <nav aria-label="Breadcrumb">
          <ol className="flex flex-wrap items-center gap-1.5 text-sm text-muted">{breadcrumb}</ol>
        </nav>
      )}
      <div className="flex flex-wrap items-end justify-between gap-x-6 gap-y-3">
        <div className="flex min-w-0 flex-col gap-1">
          <Heading
            className={
              level === "h1"
                ? "text-title font-bold tracking-tight break-words"
                : "text-xl font-bold tracking-tight break-words"
            }
          >
            {title}
          </Heading>
          {/* A div, not a p: a description may hold a list (a stream's labels). */}
          {description !== undefined && <div className="max-w-prose text-muted">{description}</div>}
        </div>
        {actions !== undefined && (
          <div className="flex flex-wrap items-center gap-2">{actions}</div>
        )}
      </div>
    </div>
  );
}

/** One step of a breadcrumb; the child is the link. Separators sit between steps only. */
export function Crumb({ children }: { children: ReactNode }) {
  return (
    <li className="group flex items-center gap-1.5 [&_a]:font-medium [&_a]:underline-offset-4 [&_a:hover]:text-foreground [&_a:hover]:underline">
      {children}
      <span aria-hidden="true" className="group-last:hidden">
        /
      </span>
    </li>
  );
}
