import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";

/**
 * Native form controls, styled. Native elements keep keyboard use, autofill rules and screen
 * reader behaviour as the platform defines them, and every size is in rem so the text-size
 * setting scales them with the text.
 */

const controlClass =
  "w-full min-w-0 rounded-md border border-line bg-surface px-3 text-sm text-foreground placeholder:text-muted aria-invalid:border-danger aria-invalid:ring-1 aria-invalid:ring-danger disabled:cursor-not-allowed disabled:opacity-60";

export function Input({ className, ...props }: ComponentProps<"input">) {
  return <input className={cn(controlClass, "h-9", className)} {...props} />;
}

export function Select({ className, ...props }: ComponentProps<"select">) {
  return <select className={cn(controlClass, "h-9 pr-8", className)} {...props} />;
}

export function Checkbox({ className, ...props }: Omit<ComponentProps<"input">, "type">) {
  return (
    <input
      type="checkbox"
      className={cn("size-4 shrink-0 rounded border-line accent-accent", className)}
      {...props}
    />
  );
}
