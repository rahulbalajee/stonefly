import { CircleAlert } from "lucide-react";
import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

/** The id of the control (or group) that shows a form path's errors; error links point here. */
export function fieldId(path: string): string {
  return `field-${path.replace(/[^A-Za-z0-9_-]/g, "-")}`;
}

/** Props that tie a control to its label, help and error text. */
export interface ControlProps {
  id: string;
  "aria-describedby"?: string;
  "aria-invalid"?: true;
  required?: boolean;
}

/** Ids of the help and error text under a control, for `aria-describedby`. */
export function describedBy(
  id: string,
  { description, errors }: { description: boolean; errors: boolean },
): string | undefined {
  const ids = [description ? `${id}-help` : "", errors ? `${id}-error` : ""].filter(Boolean);
  return ids.length === 0 ? undefined : ids.join(" ");
}

export function controlProps(
  id: string,
  { description, errors, required }: { description: boolean; errors: boolean; required?: boolean },
): ControlProps {
  const props: ControlProps = { id };
  const describing = describedBy(id, { description, errors });
  if (describing !== undefined) props["aria-describedby"] = describing;
  if (errors) props["aria-invalid"] = true;
  if (required === true) props.required = true;
  return props;
}

/** Error messages of one control or group, referenced by `aria-describedby`. */
export function FieldErrors({ id, errors }: { id: string; errors: readonly string[] }) {
  if (errors.length === 0) {
    return null;
  }
  return (
    <div id={`${id}-error`} className="flex flex-col gap-0.5">
      {errors.map((message) => (
        <p key={message} className="flex items-start gap-1.5 text-sm text-danger">
          <CircleAlert className="mt-0.5 size-3.5 shrink-0" aria-hidden="true" />
          <span>{message}</span>
        </p>
      ))}
    </div>
  );
}

interface FieldProps {
  /** The form path; the control's id derives from it. */
  path: string;
  label: ReactNode;
  description?: ReactNode;
  errors?: readonly string[];
  required?: boolean;
  className?: string;
  children: (control: ControlProps) => ReactNode;
}

/** A labelled control with optional help text and its errors. */
export function Field({
  path,
  label,
  description,
  errors = [],
  required = false,
  className,
  children,
}: FieldProps) {
  const id = fieldId(path);
  const hasDescription = description !== undefined;
  return (
    <div className={cn("flex min-w-0 flex-col gap-1.5", className)}>
      <label htmlFor={id} className="text-sm font-semibold">
        {label}
        {required && (
          <span className="font-normal text-muted">
            {" "}
            <span aria-hidden="true">(required)</span>
          </span>
        )}
      </label>
      {children(
        controlProps(id, { description: hasDescription, errors: errors.length > 0, required }),
      )}
      {hasDescription && (
        <p id={`${id}-help`} className="text-sm text-muted">
          {description}
        </p>
      )}
      <FieldErrors id={id} errors={errors} />
    </div>
  );
}
