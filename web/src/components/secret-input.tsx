import { Eye, EyeOff } from "lucide-react";
import { type ComponentProps, useState } from "react";
import { cn } from "@/lib/utils";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

type SecretInputProps = Omit<ComponentProps<"input">, "type" | "autoComplete"> & {
  /** Names the value for the show and hide button ("header 1 value"). */
  valueName: string;
};

/**
 * A secret value, hidden while typed, with a button to check it before saving. The browser is
 * asked not to remember or suggest it. Nothing here ever holds a stored secret: the API never
 * returns one, so the field only ever shows what the operator typed in this form.
 */
export function SecretInput({ valueName, className, ...props }: SecretInputProps) {
  const [visible, setVisible] = useState(false);
  return (
    <div className={cn("flex min-w-0 items-center gap-1", className)}>
      <Input
        {...props}
        type={visible ? "text" : "password"}
        autoComplete="off"
        spellCheck={false}
        autoCapitalize="off"
        className="font-mono"
      />
      <Button
        variant="ghost"
        size="icon"
        aria-label={visible ? `Hide ${valueName}` : `Show ${valueName}`}
        aria-pressed={visible}
        onClick={() => setVisible((v) => !v)}
      >
        {visible ? <EyeOff aria-hidden="true" /> : <Eye aria-hidden="true" />}
      </Button>
    </div>
  );
}
