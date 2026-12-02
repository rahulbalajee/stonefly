import { cn } from "@/lib/utils";

/** Labels as `key=value` chips, the same form the label filter takes. */
export function LabelChips({
  labels,
  className,
  emptyText = "None",
}: {
  labels: Readonly<Record<string, string>>;
  className?: string;
  emptyText?: string;
}) {
  const entries = Object.entries(labels);
  if (entries.length === 0) {
    return <span className="text-sm text-muted">{emptyText}</span>;
  }
  return (
    <ul aria-label="Labels" className={cn("flex flex-wrap gap-1", className)}>
      {entries.map(([key, value]) => (
        <li
          key={key}
          className="rounded-sm border border-line bg-surface-raised px-1.5 font-mono text-xs leading-5 font-normal break-all text-muted"
        >
          {value === "" ? key : `${key}=${value}`}
        </li>
      ))}
    </ul>
  );
}
