import { describe, expect, it } from "vitest";
import { cn } from "./utils";

describe("cn", () => {
  it("lets a later utility override an earlier one of the same kind", () => {
    expect(cn("px-3 text-sm", "px-5")).toBe("text-sm px-5");
    expect(cn("text-muted", "text-foreground")).toBe("text-foreground");
  });

  it("knows the console's own sizes and shadows, so a size never drops a colour", () => {
    // tailwind-merge reads an unknown `text-*` as a colour: without the theme's names it
    // would drop the size beside a colour, or keep two sizes.
    expect(cn("text-label text-muted")).toBe("text-label text-muted");
    expect(cn("text-heading text-sm")).toBe("text-sm");
    expect(cn("text-title text-foreground")).toBe("text-title text-foreground");
    expect(cn("shadow-card shadow-popover")).toBe("shadow-popover");
    expect(cn("max-w-page max-w-md")).toBe("max-w-md");
    expect(cn("w-sidebar w-full")).toBe("w-full");
  });
});
