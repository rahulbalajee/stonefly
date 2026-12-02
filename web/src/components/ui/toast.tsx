import { Toast } from "@base-ui/react/toast";
import { X } from "lucide-react";
import type { ReactNode } from "react";
import { cn } from "@/lib/utils";
import { buttonVariants } from "./button";

/**
 * Toasts on Base UI: short confirmations that need no answer ("Saved"). Polite by default; a
 * toast added with `priority: "high"` is announced at once. Never the only place a failure is
 * said: a failure stays on the page, beside what failed, until it is dealt with.
 *
 * Mount `ToastProvider` once around the part of the app that raises toasts, with `Toaster`
 * inside it, and add toasts with `useToastManager().add({ title, description })`.
 */
export const ToastProvider = Toast.Provider;
export const useToastManager = Toast.useToastManager;

function ToastList({ closeLabel }: { closeLabel: string }) {
  const { toasts } = Toast.useToastManager();
  return toasts.map((toast) => (
    <Toast.Root
      key={toast.id}
      toast={toast}
      data-slot="toast"
      className="flex items-start gap-3 rounded-lg border border-line bg-surface p-4 text-foreground shadow-popover"
    >
      <Toast.Content className="flex min-w-0 flex-1 flex-col gap-1">
        <Toast.Title className="text-sm font-semibold" />
        <Toast.Description className="text-sm text-muted" />
      </Toast.Content>
      <Toast.Close
        aria-label={closeLabel}
        className={cn(buttonVariants({ variant: "ghost", size: "icon" }), "-my-1 -mr-1 size-8")}
      >
        <X aria-hidden="true" />
      </Toast.Close>
    </Toast.Root>
  ));
}

/** Where toasts appear: the bottom right corner, newest at the bottom, above the page. */
export function Toaster({
  closeLabel,
  className,
}: {
  /** The accessible name of each toast's close button. */
  closeLabel: string;
  className?: string;
}): ReactNode {
  return (
    <Toast.Portal>
      <Toast.Viewport
        data-slot="toaster"
        className={cn(
          "fixed right-4 bottom-4 z-50 flex w-[24rem] max-w-[calc(100vw-2rem)] flex-col gap-2",
          className,
        )}
      >
        <ToastList closeLabel={closeLabel} />
      </Toast.Viewport>
    </Toast.Portal>
  );
}
