import { Tooltip as BaseTooltip } from "@base-ui/react/tooltip";
import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";

/**
 * A tooltip on Base UI: shown on hover and on keyboard focus, hidden by Escape. It only ever
 * repeats what the trigger's accessible name or nearby text already says, since touch screens
 * and many screen readers never show it.
 */
export const TooltipProvider = BaseTooltip.Provider;
export const Tooltip = BaseTooltip.Root;
export const TooltipTrigger = BaseTooltip.Trigger;

export function TooltipContent({
  className,
  side = "top",
  sideOffset = 6,
  ...props
}: ComponentProps<typeof BaseTooltip.Popup> & {
  side?: ComponentProps<typeof BaseTooltip.Positioner>["side"];
  sideOffset?: number;
}) {
  return (
    <BaseTooltip.Portal>
      <BaseTooltip.Positioner side={side} sideOffset={sideOffset} className="z-50">
        <BaseTooltip.Popup
          data-slot="tooltip-content"
          className={cn(
            "max-w-xs rounded-md bg-foreground px-2.5 py-1.5 text-xs text-background shadow-popover",
            className,
          )}
          {...props}
        />
      </BaseTooltip.Positioner>
    </BaseTooltip.Portal>
  );
}
