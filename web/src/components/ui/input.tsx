import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";

/**
 * Native form controls, styled. Native elements keep keyboard use, autofill rules and screen
 * reader behaviour as the platform defines them, and every size is in rem so the text-size
 * setting scales them with the text. Their edge is `line-strong`, 3:1 on every surface: an
 * input has nothing else to show where it is.
 */

const controlClass =
  "w-full min-w-0 rounded-md border border-line-strong bg-surface px-3 text-sm text-foreground shadow-xs transition-colors placeholder:text-muted/85 aria-invalid:border-danger aria-invalid:ring-1 aria-invalid:ring-danger disabled:cursor-not-allowed disabled:opacity-60";

export function Input({ className, ...props }: ComponentProps<"input">) {
  return <input data-slot="input" className={cn(controlClass, "h-9", className)} {...props} />;
}

export function Select({ className, ...props }: ComponentProps<"select">) {
  return (
    <select
      data-slot="native-select"
      className={cn(controlClass, "h-9 pr-8", className)}
      {...props}
    />
  );
}

export function Checkbox({ className, ...props }: Omit<ComponentProps<"input">, "type">) {
  return (
    <input
      type="checkbox"
      data-slot="checkbox"
      className={cn("size-4 shrink-0 rounded border-line-strong accent-accent", className)}
      {...props}
    />
  );
}
