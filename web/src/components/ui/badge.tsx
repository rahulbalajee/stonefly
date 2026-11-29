import { cva, type VariantProps } from "class-variance-authority";
import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";

/**
 * A small label on a surface: a count, a key=value label, a tag. Status badges have their own
 * component (status-badge.tsx), which adds the status's icon and word.
 */
export const badgeVariants = cva(
  "inline-flex items-center gap-1 rounded-sm border px-1.5 text-xs font-medium whitespace-nowrap",
  {
    variants: {
      variant: {
        outline: "border-line-strong/45 bg-surface text-muted",
        subtle: "border-line bg-surface-raised text-foreground",
      },
    },
    defaultVariants: { variant: "outline" },
  },
);

export function Badge({
  className,
  variant,
  ...props
}: ComponentProps<"span"> & VariantProps<typeof badgeVariants>) {
  return (
    <span data-slot="badge" className={cn(badgeVariants({ variant }), className)} {...props} />
  );
}
