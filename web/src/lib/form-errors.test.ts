import { describe, expect, it } from "vitest";
import {
  addError,
  errorEntries,
  errorsFor,
  FORM,
  hasErrors,
  hasErrorsUnder,
  splitPosition,
} from "./form-errors";

describe("form errors", () => {
  it("collects several messages per path in the order they arrive", () => {
    let errors = addError({}, "name", "is required");
    errors = addError(errors, "name", "is too long");
    errors = addError(errors, FORM, "something else");
    expect(errorsFor(errors, "name")).toEqual(["is required", "is too long"]);
    expect(errorsFor(errors, "labels")).toEqual([]);
    expect(hasErrors(errors)).toBe(true);
    expect(hasErrors({})).toBe(false);
    expect(errorEntries(errors)).toEqual([
      ["name", "is required"],
      ["name", "is too long"],
      [FORM, "something else"],
    ]);
  });

  it("does not repeat the same message for one path", () => {
    const errors = addError(addError({}, "name", "is required"), "name", "is required");
    expect(errorsFor(errors, "name")).toEqual(["is required"]);
  });

  it("finds errors below a path, but not on a sibling that shares its prefix", () => {
    const errors = addError({}, "endpoints.k1.url", "is required");
    expect(hasErrorsUnder(errors, "endpoints.k1")).toBe(true);
    expect(hasErrorsUnder(errors, "endpoints.k")).toBe(false);
    expect(hasErrorsUnder(errors, "endpoints.k10")).toBe(false);
  });
});

describe("splitPosition", () => {
  it("reads the 1-based position a server reason starts with", () => {
    expect(splitPosition("endpoint 2: must use http or https", ["endpoint", "entry"])).toEqual({
      position: 2,
      reason: "must use http or https",
    });
    expect(splitPosition("entry 1: is missing", ["endpoint", "entry"])).toEqual({
      position: 1,
      reason: "is missing",
    });
    expect(splitPosition("query parameter 12: bad name", ["query parameter"])).toEqual({
      position: 12,
      reason: "bad name",
    });
  });

  it("leaves a reason without a known position alone", () => {
    expect(splitPosition("no such auth profile", ["endpoint"])).toBeUndefined();
    expect(splitPosition("header 1: bad", ["endpoint"])).toBeUndefined();
    expect(splitPosition("endpoint 0: bad", ["endpoint"])).toBeUndefined();
    expect(splitPosition("endpoint two: bad", ["endpoint"])).toBeUndefined();
  });
});
