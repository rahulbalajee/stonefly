import { describe, expect, it } from "vitest";
import { provisionalIndex, stripRuns, stripSummary, worstStrip } from "./strip";

describe("status strips", () => {
  it("take the worst endpoint in each minute, and no data only when none has any", () => {
    expect(
      worstStrip([
        ["up", "up", null, "unknown"],
        ["degraded", null, null, "up"],
        ["down", "up", null],
      ]),
    ).toEqual(["down", "up", null, "up"]);
    expect(worstStrip([])).toEqual([]);
  });

  it("say what they show in runs, and which minutes are still counting", () => {
    const cells = [null, null, "up", "up", "up", "down", "down"] as const;
    expect(stripRuns(cells).map((r) => [r.status, r.length])).toEqual([
      [null, 2],
      ["up", 3],
      ["down", 2],
    ]);
    expect(stripSummary(cells, 5)).toBe(
      "Last 7 minutes, oldest first: no data for 2 min, up for 3 min, down for 2 min. The last 2 min are still counting.",
    );
    expect(stripSummary(cells, 7)).not.toContain("still counting");
  });

  it("find the first open minute from the strip's own times", () => {
    expect(provisionalIndex("2027-01-15T07:01:00Z", "2027-01-15T07:56:00Z")).toBe(55);
    expect(provisionalIndex("2027-01-15T07:01:00Z", "2027-01-15T06:00:00Z")).toBe(0);
  });
});
