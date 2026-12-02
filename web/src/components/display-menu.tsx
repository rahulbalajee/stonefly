import { SlidersHorizontal } from "lucide-react";
import type { RefObject } from "react";
import { TEXT_SIZES, type TextSize, THEMES, type Theme } from "@/lib/preferences";
import { usePreferences } from "@/lib/preferences-context";
import { cn } from "@/lib/utils";
import { buttonVariants } from "./ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";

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

/**
 * Theme and text size. Kept in this browser; nothing is sent to the server. `container` is the
 * landmark the menu opens in (the app's header), so it is not loose outside every landmark.
 */
export function DisplayMenu({
  className,
  container,
}: {
  className?: string;
  container?: RefObject<HTMLElement | null>;
}) {
  const { preferences, update } = usePreferences();
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        className={cn(buttonVariants({ variant: "ghost", size: "icon" }), className)}
        aria-label="Display settings"
      >
        <SlidersHorizontal aria-hidden="true" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" {...(container === undefined ? {} : { container })}>
        <DropdownMenuGroup>
          <DropdownMenuLabel>Theme</DropdownMenuLabel>
          <DropdownMenuRadioGroup
            value={preferences.theme}
            onValueChange={(value: unknown) => {
              if (isTheme(value)) update({ theme: value });
            }}
          >
            {THEMES.map((theme) => (
              <DropdownMenuRadioItem key={theme} value={theme} closeOnClick={false}>
                {THEME_LABELS[theme]}
              </DropdownMenuRadioItem>
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuGroup>
        <DropdownMenuSeparator />
        <DropdownMenuGroup>
          <DropdownMenuLabel>Text size</DropdownMenuLabel>
          <DropdownMenuRadioGroup
            value={preferences.textSize}
            onValueChange={(value: unknown) => {
              if (isTextSize(value)) update({ textSize: value });
            }}
          >
            {TEXT_SIZES.map((size) => (
              <DropdownMenuRadioItem key={size} value={size} closeOnClick={false}>
                {TEXT_SIZE_LABELS[size]}
              </DropdownMenuRadioItem>
            ))}
          </DropdownMenuRadioGroup>
        </DropdownMenuGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
