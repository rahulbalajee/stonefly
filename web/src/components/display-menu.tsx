import { Menu } from "@base-ui/react/menu";
import { Check, SlidersHorizontal } from "lucide-react";
import { TEXT_SIZES, type TextSize, THEMES, type Theme } from "@/lib/preferences";
import { usePreferences } from "@/lib/preferences-context";
import { buttonVariants } from "./ui/button";

const THEME_LABELS: Record<Theme, string> = {
  system: "Match system",
  light: "Light",
  dark: "Dark",
};

const TEXT_SIZE_LABELS: Record<TextSize, string> = {
  default: "Default",
  large: "Large",
  larger: "Larger",
};

function isTheme(value: unknown): value is Theme {
  return THEMES.some((theme) => theme === value);
}

function isTextSize(value: unknown): value is TextSize {
  return TEXT_SIZES.some((size) => size === value);
}

const itemClass =
  "flex cursor-default select-none items-center gap-2 rounded-sm py-1.5 pr-3 pl-7 text-sm outline-none data-[highlighted]:bg-surface-raised relative";

/** Theme and text size. Kept in this browser; nothing is sent to the server. */
export function DisplayMenu() {
  const { preferences, update } = usePreferences();
  return (
    <Menu.Root>
      <Menu.Trigger
        className={buttonVariants({ variant: "ghost", size: "icon" })}
        aria-label="Display settings"
      >
        <SlidersHorizontal aria-hidden="true" />
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Positioner sideOffset={6} align="end">
          <Menu.Popup className="min-w-48 rounded-md border border-line bg-surface p-1 text-foreground shadow-lg">
            <Menu.Group>
              <Menu.GroupLabel className="px-2 py-1.5 text-xs font-medium text-muted">
                Theme
              </Menu.GroupLabel>
              <Menu.RadioGroup
                value={preferences.theme}
                onValueChange={(value: unknown) => {
                  if (isTheme(value)) update({ theme: value });
                }}
              >
                {THEMES.map((theme) => (
                  <Menu.RadioItem
                    key={theme}
                    value={theme}
                    closeOnClick={false}
                    className={itemClass}
                  >
                    <Menu.RadioItemIndicator className="absolute left-2">
                      <Check className="size-3.5" aria-hidden="true" />
                    </Menu.RadioItemIndicator>
                    {THEME_LABELS[theme]}
                  </Menu.RadioItem>
                ))}
              </Menu.RadioGroup>
            </Menu.Group>
            <Menu.Separator className="my-1 h-px bg-line" />
            <Menu.Group>
              <Menu.GroupLabel className="px-2 py-1.5 text-xs font-medium text-muted">
                Text size
              </Menu.GroupLabel>
              <Menu.RadioGroup
                value={preferences.textSize}
                onValueChange={(value: unknown) => {
                  if (isTextSize(value)) update({ textSize: value });
                }}
              >
                {TEXT_SIZES.map((size) => (
                  <Menu.RadioItem
                    key={size}
                    value={size}
                    closeOnClick={false}
                    className={itemClass}
                  >
                    <Menu.RadioItemIndicator className="absolute left-2">
                      <Check className="size-3.5" aria-hidden="true" />
                    </Menu.RadioItemIndicator>
                    {TEXT_SIZE_LABELS[size]}
                  </Menu.RadioItem>
                ))}
              </Menu.RadioGroup>
            </Menu.Group>
          </Menu.Popup>
        </Menu.Positioner>
      </Menu.Portal>
    </Menu.Root>
  );
}
