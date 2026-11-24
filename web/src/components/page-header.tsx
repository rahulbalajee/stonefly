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

/** The heading row of a page: where it sits, its title, and what can be done from it. */
export function PageHeader({
  title,
  description,
  actions,
  breadcrumb,
  level = "h1",
}: PageHeaderProps) {
  const Heading = level;
  return (
    <div className="flex flex-col gap-2">
      {breadcrumb !== undefined && (
        <nav aria-label="Breadcrumb">
          <ol className="flex flex-wrap items-center gap-1.5 text-sm text-muted">{breadcrumb}</ol>
        </nav>
      )}
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0">
          <Heading
            className={
              level === "h1"
                ? "text-2xl font-semibold tracking-tight break-words"
                : "text-xl font-semibold tracking-tight break-words"
            }
          >
            {title}
          </Heading>
          {/* A div, not a p: a description may hold a list (a stream's labels). */}
          {description !== undefined && <div className="text-muted">{description}</div>}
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
    <li className="group flex items-center gap-1.5 [&_a]:underline-offset-4 [&_a:hover]:text-foreground [&_a:hover]:underline">
      {children}
      <span aria-hidden="true" className="group-last:hidden">
        /
      </span>
    </li>
  );
}
