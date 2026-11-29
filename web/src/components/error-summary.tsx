import { CircleAlert } from "lucide-react";
import type { Ref } from "react";
import { errorEntries, FORM, type FormErrors, hasErrors } from "@/lib/form-errors";
import { fieldId } from "./ui/field";

interface ErrorSummaryProps {
  errors: FormErrors;
  /** The words that name a form path in the summary ("Endpoint 2 URL"). */
  labelFor: (path: string) => string;
  ref?: Ref<HTMLDivElement>;
}

/**
 * Every error of a form in one list at its top. It is announced when it appears and takes
 * focus after a failed save, and each entry links to the field it is about, so a keyboard or
 * screen reader user reaches each problem without hunting for it.
 */
export function ErrorSummary({ errors, labelFor, ref }: ErrorSummaryProps) {
  if (!hasErrors(errors)) {
    return null;
  }
  return (
    <div
      ref={ref}
      role="alert"
      tabIndex={-1}
      aria-labelledby="error-summary-title"
      className="flex items-start gap-3 rounded-md border border-danger/40 border-l-4 border-l-danger bg-tint-down p-4"
    >
      <CircleAlert className="mt-0.5 size-5 shrink-0 text-danger" aria-hidden="true" />
      <div className="flex min-w-0 flex-col gap-1">
        <p id="error-summary-title" className="font-semibold">
          This could not be saved
        </p>
        <ul className="flex flex-col gap-1 text-sm">
          {errorEntries(errors).map(([path, message]) => (
            <li key={`${path}:${message}`} className="break-words">
              {path === FORM ? (
                message
              ) : (
                <a
                  href={`#${fieldId(path)}`}
                  className="text-danger underline underline-offset-4"
                  onClick={(event) => {
                    // Focus the field itself: following the link only scrolls to it.
                    const target = document.getElementById(fieldId(path));
                    if (target !== null) {
                      event.preventDefault();
                      target.focus();
                      // Absent in jsdom.
                      if (typeof target.scrollIntoView === "function") {
                        target.scrollIntoView({ block: "center" });
                      }
                    }
                  }}
                >
                  {labelFor(path)}: {message}
                </a>
              )}
            </li>
          ))}
        </ul>
      </div>
    </div>
  );
}
