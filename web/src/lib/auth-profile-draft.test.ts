import { describe, expect, it } from "vitest";
import type { AuthProfile } from "@/api/client";
import {
  type AuthProfileDraft,
  authProfileErrors,
  draftFromProfile,
  emptyAuthProfile,
  mergeAuthProfileAfterConflict,
  toCreateAuthProfile,
  toUpdateAuthProfile,
  validateAuthProfile,
} from "./auth-profile-draft";
import { errorsFor, FORM } from "./form-errors";

function profile(overrides: Partial<AuthProfile> = {}): AuthProfile {
  return {
    id: "0000000a-0000-4000-8000-000000000001",
    name: "CDN token",
    allowed_hosts: ["cdn.example.com", "*.example.net"],
    credential: {
      kind: "static",
      header_names: ["x-token"],
      query_parameter_names: ["t"],
      cookie_names: [],
      bearer_token_set: true,
    },
    version: 2,
    created_at: "2027-01-15T08:00:00Z",
    updated_at: "2027-01-15T08:00:00Z",
    ...overrides,
  };
}

function filled(): AuthProfileDraft {
  const draft = emptyAuthProfile();
  draft.name = "CDN token";
  draft.allowedHosts = [
    { key: "h1", value: "cdn.example.com" },
    { key: "h2", value: "" },
  ];
  draft.credential.headers = [
    { key: "c1", name: "X-Token", value: "synthetic-header-value" },
    { key: "c2", name: "", value: "" },
  ];
  draft.credential.queryParameters = [{ key: "c3", name: "t", value: "synthetic-query-value" }];
  draft.credential.bearerToken = "synthetic-bearer-value";
  return draft;
}

describe("a new auth profile", () => {
  it("starts empty with the credential editor open", () => {
    const draft = emptyAuthProfile();
    expect(draft.replaceCredential).toBe(true);
    expect(draft.allowedHosts).toHaveLength(1);
  });

  it("becomes a create request without blank rows", () => {
    expect(toCreateAuthProfile(filled())).toEqual({
      name: "CDN token",
      allowed_hosts: ["cdn.example.com"],
      credential: {
        kind: "static",
        headers: { "X-Token": "synthetic-header-value" },
        query_parameters: { t: "synthetic-query-value" },
        cookies: {},
        bearer_token: "synthetic-bearer-value",
      },
    });
  });

  it("sends no bearer token when the field is empty", () => {
    const draft = filled();
    draft.credential.bearerToken = "";
    expect(toCreateAuthProfile(draft).credential).not.toHaveProperty("bearer_token");
  });
});

describe("validateAuthProfile", () => {
  it("accepts a complete draft", () => {
    expect(validateAuthProfile(filled())).toEqual({});
  });

  it("asks for a name, a host and at least one credential value", () => {
    const draft = emptyAuthProfile();
    const errors = validateAuthProfile(draft);
    expect(errorsFor(errors, "name")).toEqual(["Enter a name."]);
    expect(errorsFor(errors, "allowedHosts")).toEqual(["Add at least one host."]);
    expect(errorsFor(errors, "credential")).toEqual([
      "Add at least one header, query parameter, cookie or bearer token.",
    ]);
  });

  it("asks for the missing half of a row and refuses repeated names", () => {
    const draft = filled();
    draft.credential.headers = [
      { key: "a", name: "X-Token", value: "" },
      { key: "b", name: "", value: "synthetic" },
      { key: "c", name: "x-token", value: "synthetic" },
    ];
    draft.credential.cookies = [
      { key: "d", name: "session", value: "1" },
      { key: "e", name: "Session", value: "2" },
    ];
    const errors = validateAuthProfile(draft);
    expect(errorsFor(errors, "credential.headers.a")).toEqual(["Enter a value."]);
    expect(errorsFor(errors, "credential.headers.b")).toEqual(["Enter a name."]);
    // Header names ignore case; cookie names do not.
    expect(errorsFor(errors, "credential.headers.c")).toEqual(["Header 3 repeats header 1."]);
    expect(errorsFor(errors, "credential.cookies.e")).toEqual([]);
  });

  it("checks nothing about the credential while the stored one is kept", () => {
    const draft = draftFromProfile(profile());
    expect(draft.replaceCredential).toBe(false);
    expect(validateAuthProfile(draft)).toEqual({});
  });
});

describe("editing", () => {
  it("never carries a secret value, only the names the server reports", () => {
    const draft = draftFromProfile(profile());
    expect(draft.credential.headers.map((r) => [r.name, r.value])).toEqual([["x-token", ""]]);
    expect(draft.credential.queryParameters.map((r) => [r.name, r.value])).toEqual([["t", ""]]);
    expect(draft.credential.bearerToken).toBe("");
    expect(draft.bearerTokenSet).toBe(true);
  });

  it("sends only changed fields and leaves the stored credential alone", () => {
    const base = profile();
    const draft = draftFromProfile(base);
    expect(toUpdateAuthProfile(base, draft)).toBeNull();

    draft.name = "CDN token 2";
    expect(toUpdateAuthProfile(base, draft)).toEqual({ version: 2, name: "CDN token 2" });

    draft.allowedHosts = [{ key: "x", value: "cdn.example.com" }];
    expect(toUpdateAuthProfile(base, draft)).toEqual({
      version: 2,
      name: "CDN token 2",
      allowed_hosts: ["cdn.example.com"],
    });
  });

  it("replaces the whole credential when asked to", () => {
    const base = profile();
    const draft = draftFromProfile(base);
    draft.replaceCredential = true;
    draft.credential.headers = [{ key: "a", name: "x-token", value: "synthetic-new" }];
    draft.credential.queryParameters = [];
    draft.credential.bearerToken = "";
    expect(toUpdateAuthProfile(base, draft)).toEqual({
      version: 2,
      credential: {
        kind: "static",
        headers: { "x-token": "synthetic-new" },
        query_parameters: {},
        cookies: {},
      },
    });
  });
});

describe("authProfileErrors", () => {
  it("routes each server error to its field and an entry error to the row that was sent", () => {
    const draft = filled();
    // A blank row between two real ones is not sent, so server positions skip it.
    draft.allowedHosts = [
      { key: "h1", value: "cdn.example.com" },
      { key: "h2", value: " " },
      { key: "h3", value: "bad host" },
    ];
    draft.credential.headers = [
      { key: "c0", name: "", value: "" },
      { key: "c1", name: "X-Token", value: "v" },
      { key: "c2", name: "Bad Name", value: "v" },
    ];
    const errors = authProfileErrors(
      [
        { field: "name", reason: "must be 1 to 100 characters long" },
        { field: "allowed_hosts", reason: "host 2: must be a host name" },
        { field: "credential.headers", reason: "header 2: the name must be an HTTP token" },
        { field: "credential.query_parameters", reason: "query parameter 9: bad" },
        { field: "credential.bearer_token", reason: "must not be empty" },
        { field: "credential", reason: "has the wrong type" },
        { field: "body", reason: "has a field this request does not accept" },
      ],
      draft,
    );
    expect(errorsFor(errors, "name")).toEqual(["must be 1 to 100 characters long"]);
    expect(errorsFor(errors, "allowedHosts.h3")).toEqual(["must be a host name"]);
    expect(errorsFor(errors, "credential.headers.c2")).toEqual(["the name must be an HTTP token"]);
    expect(errorsFor(errors, "credential.queryParameters")).toEqual(["query parameter 9: bad"]);
    expect(errorsFor(errors, "credential.bearerToken")).toEqual(["must not be empty"]);
    expect(errorsFor(errors, "credential")).toEqual(["has the wrong type"]);
    expect(errorsFor(errors, FORM)).toEqual(["body: has a field this request does not accept"]);
  });

  it("follows the order JSON gives the names, which puts integer-like ones first", () => {
    const draft = filled();
    draft.credential.cookies = [
      { key: "k1", name: "session", value: "v" },
      { key: "k2", name: "42", value: "v" },
    ];
    const errors = authProfileErrors(
      [{ field: "credential.cookies", reason: "cookie 1: the name is refused" }],
      draft,
    );
    expect(errorsFor(errors, "credential.cookies.k2")).toEqual(["the name is refused"]);
  });
});

describe("mergeAuthProfileAfterConflict", () => {
  it("keeps the user's changes and the typed credential, and takes the rest from the latest", () => {
    const base = profile();
    const draft = draftFromProfile(base);
    draft.name = "Mine";
    draft.replaceCredential = true;
    draft.credential.headers = [{ key: "a", name: "x-token", value: "synthetic-typed" }];
    const latest = profile({ version: 3, allowed_hosts: ["cdn.example.com"] });

    const merged = mergeAuthProfileAfterConflict(base, draft, latest);
    expect(merged.name).toBe("Mine");
    expect(merged.allowedHosts.map((h) => h.value)).toEqual(["cdn.example.com"]);
    expect(merged.replaceCredential).toBe(true);
    expect(merged.credential.headers.map((r) => r.value)).toEqual(["synthetic-typed"]);
    expect(toUpdateAuthProfile(latest, merged)).toMatchObject({ version: 3, name: "Mine" });
  });
});
