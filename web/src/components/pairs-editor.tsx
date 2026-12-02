import { Plus, X } from "lucide-react";
import { type ReactNode, useRef } from "react";
import { newRow, type PairRow } from "@/lib/pairs";
import { SecretInput } from "./secret-input";
import { Button } from "./ui/button";
import { FieldErrors, fieldId } from "./ui/field";
import { Input } from "./ui/input";

interface PairsEditorProps {
  /** Form path of the whole list; row errors use `<path>.<row key>`. */
  path: string;
  legend: string;
  description?: ReactNode;
  rows: readonly PairRow[];
  onChange: (rows: PairRow[]) => void;
  /** One row, capitalised: "Label", "Header". */
  noun: string;
  nameLabel: string;
  valueLabel: string;
  /** Errors about the list as a whole. */
  errors?: readonly string[];
  /** Errors about one row. */
  rowErrors?: (key: string) => readonly string[];
  /** Values are secrets: typed hidden, never prefilled. */
  secret?: boolean;
  namePlaceholder?: string;
  valuePlaceholder?: string;
}

/**
 * Name and value rows: labels, and the headers, query parameters and cookies of a credential.
 * Each input is named with its row ("Label 2 key") so it makes sense out of context, and
 * removing a row moves focus to a control that still exists.
 */
export function PairsEditor({
  path,
  legend,
  description,
  rows,
  onChange,
  noun,
  nameLabel,
  valueLabel,
  errors = [],
  rowErrors = () => [],
  secret = false,
  namePlaceholder,
  valuePlaceholder,
}: PairsEditorProps) {
  const id = fieldId(path);
  const addRef = useRef<HTMLButtonElement>(null);
  const lower = noun.toLowerCase();

  const update = (key: string, change: Partial<PairRow>) =>
    onChange(rows.map((row) => (row.key === key ? { ...row, ...change } : row)));

  return (
    <fieldset
      id={id}
      tabIndex={-1}
      aria-describedby={
        [description === undefined ? "" : `${id}-help`, errors.length > 0 ? `${id}-error` : ""]
          .filter(Boolean)
          .join(" ") || undefined
      }
      className="flex min-w-0 flex-col gap-2"
    >
      <legend className="mb-1.5 text-sm font-semibold">{legend}</legend>
      {description !== undefined && (
        <p id={`${id}-help`} className="-mt-1 text-sm text-muted">
          {description}
        </p>
      )}
      <FieldErrors id={id} errors={errors} />
      {rows.length > 0 && (
        <div
          aria-hidden="true"
          className="hidden grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_2.25rem] gap-2 text-label font-semibold text-muted sm:grid"
        >
          <span>{nameLabel}</span>
          <span>{valueLabel}</span>
        </div>
      )}
      <ul className="flex flex-col gap-2">
        {rows.map((row, index) => {
          const position = index + 1;
          const rowPath = `${path}.${row.key}`;
          const rowId = fieldId(rowPath);
          const messages = rowErrors(row.key);
          const invalid = messages.length > 0 ? { "aria-invalid": true as const } : {};
          const describedByError =
            messages.length > 0 ? { "aria-describedby": `${rowId}-error` } : {};
          return (
            <li key={row.key} className="flex flex-col gap-1">
              <div className="grid grid-cols-[minmax(0,1fr)_2.25rem] gap-2 sm:grid-cols-[minmax(0,1fr)_minmax(0,1.5fr)_2.25rem]">
                <Input
                  id={rowId}
                  aria-label={`${noun} ${position} ${nameLabel.toLowerCase()}`}
                  value={row.name}
                  placeholder={namePlaceholder}
                  autoComplete="off"
                  spellCheck={false}
                  onChange={(event) => update(row.key, { name: event.target.value })}
                  {...invalid}
                  {...describedByError}
                />
                <div className="col-start-1 row-start-2 sm:col-start-auto sm:row-start-auto">
                  {secret ? (
                    <SecretInput
                      aria-label={`${noun} ${position} ${valueLabel.toLowerCase()}`}
                      valueName={`${lower} ${position} ${valueLabel.toLowerCase()}`}
                      value={row.value}
                      placeholder={valuePlaceholder}
                      onChange={(event) => update(row.key, { value: event.target.value })}
                      {...invalid}
                      {...describedByError}
                    />
                  ) : (
                    <Input
                      aria-label={`${noun} ${position} ${valueLabel.toLowerCase()}`}
                      value={row.value}
                      placeholder={valuePlaceholder}
                      autoComplete="off"
                      onChange={(event) => update(row.key, { value: event.target.value })}
                      {...invalid}
                      {...describedByError}
                    />
                  )}
                </div>
                <Button
                  variant="ghost"
                  size="icon"
                  className="col-start-2 row-start-1 sm:col-start-auto sm:row-start-auto"
                  aria-label={`Remove ${lower} ${position}`}
                  onClick={() => {
                    onChange(rows.filter((r) => r.key !== row.key));
                    addRef.current?.focus();
                  }}
                >
                  <X aria-hidden="true" />
                </Button>
              </div>
              <FieldErrors id={rowId} errors={messages} />
            </li>
          );
        })}
      </ul>
      <div>
        <Button ref={addRef} size="sm" onClick={() => onChange([...rows, newRow()])}>
          <Plus aria-hidden="true" />
          Add {lower}
        </Button>
      </div>
    </fieldset>
  );
}
