import { describe, expect, it } from "vitest";
import { duplicateRows, type PairRow, recordFromRows, rowsFromRecord, sameRecord } from "./pairs";

const row = (key: string, name: string, value: string): PairRow => ({ key, name, value });

describe("pairs", () => {
  it("turns a record into rows with fresh keys, in the record's order", () => {
    const rows = rowsFromRecord({ customer: "Example Sports", tier: "premium" });
    expect(rows.map((r) => [r.name, r.value])).toEqual([
      ["customer", "Example Sports"],
      ["tier", "premium"],
    ]);
    expect(new Set(rows.map((r) => r.key)).size).toBe(2);
  });

  it("builds a record from rows, trimming names and skipping blank rows", () => {
    expect(
      recordFromRows([row("a", " tier ", "premium"), row("b", "", ""), row("c", "flag", "")]),
    ).toEqual({ tier: "premium", flag: "" });
  });

  it("keeps the rows' order in the record it sends", () => {
    const record = recordFromRows([row("a", "z-last", "1"), row("b", "a-first", "2")]);
    expect(Object.keys(record)).toEqual(["z-last", "a-first"]);
  });

  it("finds rows that repeat an earlier name, by position", () => {
    const rows = [row("a", "tier", "1"), row("b", "Tier", "2"), row("c", "tier", "3")];
    expect(duplicateRows(rows, { ignoreCase: false })).toEqual(new Map([["c", 1]]));
    expect(duplicateRows(rows, { ignoreCase: true })).toEqual(
      new Map([
        ["b", 1],
        ["c", 1],
      ]),
    );
  });

  it("compares records ignoring key order", () => {
    expect(sameRecord({ a: "1", b: "2" }, { b: "2", a: "1" })).toBe(true);
    expect(sameRecord({ a: "1" }, { a: "1", b: "" })).toBe(false);
    expect(sameRecord({ a: "1" }, { a: "2" })).toBe(false);
  });
});
