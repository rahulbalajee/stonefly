import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { NotLive } from "./not-live";
import { StatusBadge } from "./status-badge";
import { StatusStrip } from "./status-strip";

const AS_OF = Date.parse("2027-01-15T08:00:00Z");

/** The element and everything in it, for checks on their classes. */
function subtree(element: Element): Element[] {
  return [element, ...element.querySelectorAll("*")];
}

describe("a status the page cannot vouch for", () => {
  it.each([false, true])("is drawn in the not-live tokens, never faded (pill: %s)", (pill) => {
    render(
      <NotLive asOf={AS_OF}>
        <StatusBadge status="down" pill={pill} />
      </NotLive>,
    );
    const badge = screen.getByText("Down");
    // Fading with opacity took the pills' words under 4.5:1 and most marks under 3:1.
    for (const element of subtree(badge)) {
      expect(element.getAttribute("class") ?? "").not.toMatch(/opacity-|grayscale/);
    }
    expect(badge).toHaveClass("text-muted");
    expect(badge.querySelector("svg")).toHaveClass("text-stale");
    expect(badge.querySelector("svg")).not.toHaveClass("text-status-down");
    if (pill) {
      expect(badge).toHaveClass("border-stale");
      expect(badge).not.toHaveClass("border-status-down", "bg-tint-down");
    }
  });

  it("keeps its own colour while live", () => {
    render(<StatusBadge status="down" pill />);
    const badge = screen.getByText("Down");
    expect(badge).toHaveClass("border-status-down", "bg-tint-down");
    expect(badge.querySelector("svg")).toHaveClass("text-status-down");
  });

  it("draws a strip's cells in the not-live mark, never faded", () => {
    render(
      <NotLive asOf={AS_OF}>
        <StatusStrip
          cells={["up", "down", null]}
          start="2027-01-15T07:57:00Z"
          provisionalFrom={3}
        />
      </NotLive>,
    );
    const strip = screen.getByRole("img");
    for (const element of subtree(strip)) {
      expect(element.getAttribute("class") ?? "").not.toMatch(/opacity-|grayscale/);
    }
    const cells = [...strip.querySelectorAll("[data-status]")];
    expect(cells).toHaveLength(3);
    for (const cell of cells) expect(cell).toHaveClass("bg-stale");
    // The heights still tell the statuses apart.
    expect(cells.map((cell) => (cell as HTMLElement).style.height)).toEqual(["35%", "100%", "15%"]);
  });
});
