import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";

/**
 * Tables, the console's main grammar: a raised header row, rules between rows, and a scroll
 * of their own when larger text or a narrow window makes them wider than the card. The first
 * and last columns line up with the card's own padding.
 */
export function Table({ className, ...props }: ComponentProps<"table">) {
  return (
    <div data-slot="table-container" className="w-full overflow-x-auto">
      <table
        data-slot="table"
        className={cn("w-full border-collapse text-left text-sm", className)}
        {...props}
      />
    </div>
  );
}

/** Says what the table holds. Hidden by default: most tables sit under a heading that says it. */
export function TableCaption({ className, ...props }: ComponentProps<"caption">) {
  return <caption data-slot="table-caption" className={cn("sr-only", className)} {...props} />;
}

export function TableHeader({ className, ...props }: ComponentProps<"thead">) {
  return (
    <thead
      data-slot="table-header"
      className={cn("bg-surface-raised [&_tr]:border-b [&_tr]:border-line", className)}
      {...props}
    />
  );
}

export function TableBody({ className, ...props }: ComponentProps<"tbody">) {
  return (
    <tbody
      data-slot="table-body"
      className={cn("[&_tr:last-child]:border-b-0", className)}
      {...props}
    />
  );
}

export function TableRow({ className, ...props }: ComponentProps<"tr">) {
  return <tr data-slot="table-row" className={cn("border-b border-line", className)} {...props} />;
}

const edge = "px-3 first:pl-5 last:pr-5";

/** A column's header: small, muted and bold, above a rule. */
export function TableHead({ className, scope = "col", ...props }: ComponentProps<"th">) {
  return (
    <th
      data-slot="table-head"
      scope={scope}
      className={cn(
        edge,
        "py-2.5 text-label font-semibold whitespace-nowrap text-muted",
        className,
      )}
      {...props}
    />
  );
}

/** A row's header: the cell that names the row (an endpoint, a check, an agent). */
export function TableRowHeader({ className, ...props }: ComponentProps<"th">) {
  return (
    <th
      data-slot="table-row-header"
      scope="row"
      className={cn(edge, "py-3 align-top font-semibold", className)}
      {...props}
    />
  );
}

export function TableCell({ className, ...props }: ComponentProps<"td">) {
  return <td data-slot="table-cell" className={cn(edge, "py-3 align-top", className)} {...props} />;
}
