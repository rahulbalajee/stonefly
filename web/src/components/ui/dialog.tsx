import { Dialog as BaseDialog } from "@base-ui/react/dialog";
import { X } from "lucide-react";
import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";
import { buttonVariants } from "./button";

/**
 * A modal dialog on Base UI: focus moves in and stays until it closes, Escape closes it, and
 * focus goes back to what opened it. Use the alert dialog for a confirmation that must be
 * answered.
 */
export const Dialog = BaseDialog.Root;
export const DialogTrigger = BaseDialog.Trigger;
export const DialogClose = BaseDialog.Close;

/** Shared with the alert dialog: the dimmed page and the panel above it. */
export const overlayClass = "fixed inset-0 z-50 bg-black/45";
export const panelClass =
  "fixed top-1/2 left-1/2 z-50 flex max-h-[calc(100dvh-2rem)] w-[34rem] max-w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 flex-col gap-4 overflow-y-auto rounded-lg border border-line bg-surface p-6 text-foreground shadow-popover";

export function DialogContent({
  className,
  children,
  closeLabel,
  ...props
}: ComponentProps<typeof BaseDialog.Popup> & {
  /** The accessible name of the corner close button; no button without it. */
  closeLabel?: string;
}) {
  return (
    <BaseDialog.Portal>
      <BaseDialog.Backdrop data-slot="dialog-overlay" className={overlayClass} />
      <BaseDialog.Popup data-slot="dialog-content" className={cn(panelClass, className)} {...props}>
        {children}
        {closeLabel !== undefined && (
          <BaseDialog.Close
            aria-label={closeLabel}
            className={cn(
              buttonVariants({ variant: "ghost", size: "icon" }),
              "absolute top-3 right-3",
            )}
          >
            <X aria-hidden="true" />
          </BaseDialog.Close>
        )}
      </BaseDialog.Popup>
    </BaseDialog.Portal>
  );
}

export function DialogHeader({ className, ...props }: ComponentProps<"div">) {
  return (
    <div data-slot="dialog-header" className={cn("flex flex-col gap-1.5", className)} {...props} />
  );
}

export function DialogFooter({ className, ...props }: ComponentProps<"div">) {
  return (
    <div
      data-slot="dialog-footer"
      className={cn("flex flex-wrap justify-end gap-2", className)}
      {...props}
    />
  );
}

export function DialogTitle({ className, ...props }: ComponentProps<typeof BaseDialog.Title>) {
  return (
    <BaseDialog.Title
      data-slot="dialog-title"
      className={cn("text-lg font-semibold tracking-tight", className)}
      {...props}
    />
  );
}

export function DialogDescription({
  className,
  ...props
}: ComponentProps<typeof BaseDialog.Description>) {
  return (
    <BaseDialog.Description
      data-slot="dialog-description"
      className={cn("text-sm text-muted", className)}
      {...props}
    />
  );
}
