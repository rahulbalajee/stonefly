import { type ClassValue, clsx } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

/**
 * tailwind-merge with the theme's own names (styles.css). Without them it reads `text-label`
 * as a colour, so `cn("text-label text-muted")` would drop the size.
 */
const twMerge = extendTailwindMerge({
  extend: {
    theme: {
      text: ["label", "heading", "title", "figure"],
      shadow: ["card", "popover"],
      container: ["page"],
      spacing: ["sidebar"],
    },
  },
});

/** Joins class names and lets later Tailwind utilities override earlier conflicting ones. */
export function cn(...inputs: ClassValue[]): string {
  return twMerge(clsx(inputs));
}
