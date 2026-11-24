import { describe, expect, it } from "vitest";
import type { Channel, Endpoint } from "@/api/client";
import { errorsFor, FORM } from "./form-errors";
import type { PairRow } from "./pairs";
import {
  applySaved,
  atSavedVersion,
  draftFromSaved,
  type EndpointDraft,
  emptyStream,
  endpointPath,
  mergeAfterConflict,
  newEndpoint,
  planStreamSave,
  type SaveOp,
  type StreamDraft,
  streamCreateErrors,
  temporaryEndpointName,
  toCreateChannel,
  validateStream,
} from "./stream-draft";

const STANDARD = "00000000-0000-0000-0000-000000000b02";
const FULL = "00000000-0000-0000-0000-000000000b03";
const PROFILE = "0000000a-0000-4000-8000-000000000001";
const CHANNEL_ID = "0000000c-0000-4000-8000-000000000001";

function channel(overrides: Partial<Channel> = {}): Channel {
  return {
    id: CHANNEL_ID,
    name: "Example Sports 1",
    labels: { customer: "example-sports", tier: "premium" },
    version: 3,
    created_at: "2027-01-15T08:00:00Z",
    updated_at: "2027-01-15T08:00:00Z",
    ...overrides,
  };
}

function endpoint(n: number, overrides: Partial<Endpoint> = {}): Endpoint {
  return {
    id: `0000000e-0000-4000-8000-00000000000${n}`,
    channel_id: CHANNEL_ID,
    name: n === 1 ? "primary" : `cdn-${n}`,
    labels: {},
    format: "hls",
    source: { kind: "static", url: `https://cdn${n}.example.com/live/master.m3u8` },
    auth_profile_id: null,
    probe_profile_id: STANDARD,
    enabled: true,
    version: 1,
    created_at: "2027-01-15T08:00:00Z",
    updated_at: "2027-01-15T08:00:00Z",
    ...overrides,
  };
}

const labelRow = (name: string, value: string): PairRow => ({ key: `l-${name}`, name, value });

function filledDraft(): StreamDraft {
  const first: EndpointDraft = {
    ...newEndpoint(STANDARD, "primary"),
    url: "https://cdn.example.com/live/master.m3u8",
  };
  const second: EndpointDraft = {
    ...newEndpoint(FULL, "backup"),
    url: "https://backup.example.com/live/master.m3u8",
    authProfileId: PROFILE,
    labels: [labelRow("cdn", "b")],
  };
  return {
    name: "Example Sports 1",
    labels: [labelRow("customer", "example-sports"), labelRow("", "")],
    endpoints: [first, second],
  };
}

describe("a new stream", () => {
  it("starts with one endpoint named primary on the default probe profile", () => {
    const draft = emptyStream(STANDARD);
    expect(draft.name).toBe("");
    expect(draft.endpoints).toHaveLength(1);
    expect(draft.endpoints[0]).toMatchObject({
      id: null,
      name: "primary",
      url: "",
      probeProfileId: STANDARD,
      authProfileId: "",
      enabled: true,
    });
  });

  it("becomes one create request with its endpoints inline, without blank labels", () => {
    expect(toCreateChannel(filledDraft())).toEqual({
      name: "Example Sports 1",
      labels: { customer: "example-sports" },
      endpoints: [
        {
          name: "primary",
          labels: {},
          source: { kind: "static", url: "https://cdn.example.com/live/master.m3u8" },
          auth_profile_id: null,
          probe_profile_id: STANDARD,
          enabled: true,
        },
        {
          name: "backup",
          labels: { cdn: "b" },
          source: { kind: "static", url: "https://backup.example.com/live/master.m3u8" },
          auth_profile_id: PROFILE,
          probe_profile_id: FULL,
          enabled: true,
        },
      ],
    });
  });

  it("leaves the probe profile to the server when none is chosen", () => {
    const draft = filledDraft();
    draft.endpoints = [{ ...draft.endpoints[0], probeProfileId: "" } as EndpointDraft];
    const body = toCreateChannel(draft);
    expect(body.endpoints?.[0]).not.toHaveProperty("probe_profile_id");
  });

  it("trims the names and the URL it sends", () => {
    const draft = filledDraft();
    draft.name = "  Example Sports 1 ";
    draft.endpoints = [
      { ...draft.endpoints[0], name: " primary ", url: " https://cdn.example.com/a.m3u8 " },
    ] as EndpointDraft[];
    const body = toCreateChannel(draft);
    expect(body.name).toBe("Example Sports 1");
    expect(body.endpoints?.[0]?.name).toBe("primary");
    expect(body.endpoints?.[0]?.source.url).toBe("https://cdn.example.com/a.m3u8");
  });
});

describe("validateStream", () => {
  it("accepts a complete draft", () => {
    expect(validateStream(filledDraft())).toEqual({});
  });

  it("asks for a name, at least one endpoint, and a name and URL per endpoint", () => {
    const draft = filledDraft();
    draft.name = " ";
    const blank = { ...newEndpoint(STANDARD, ""), key: "blank" };
    draft.endpoints = [blank];
    const errors = validateStream(draft);
    expect(errorsFor(errors, "name")).toEqual(["Enter a name."]);
    expect(errorsFor(errors, endpointPath("blank", "name"))).toEqual(["Enter a name."]);
    expect(errorsFor(errors, endpointPath("blank", "url"))).toEqual(["Enter the playlist URL."]);

    draft.endpoints = [];
    expect(errorsFor(validateStream(draft), "endpoints")).toEqual(["Add at least one endpoint."]);
  });

  it("refuses a label key used twice, which a JSON object would silently merge", () => {
    const draft = filledDraft();
    draft.labels = [labelRow("tier", "a"), { key: "second", name: "tier", value: "b" }];
    expect(errorsFor(validateStream(draft), "labels")).toEqual([
      "Label 2 repeats the key of label 1.",
    ]);
  });
});

describe("streamCreateErrors", () => {
  it("puts an inline endpoint's error on that endpoint's field, without the position", () => {
    const draft = filledDraft();
    const [first, second] = draft.endpoints as [EndpointDraft, EndpointDraft];
    const errors = streamCreateErrors(
      [
        { field: "name", reason: "must be 1 to 200 characters long" },
        { field: "labels", reason: 'label key "Tier" may contain only lowercase a-z' },
        { field: "endpoints.source.url", reason: "endpoint 2: must not carry a user name" },
        { field: "endpoints.name", reason: "endpoint 1: must be 1 to 100 characters long" },
        { field: "endpoints.source", reason: "entry 2: is missing" },
        { field: "endpoints.labels", reason: "endpoint 2: at most 32 labels are allowed" },
        { field: "endpoints.auth_profile_id", reason: "no such auth profile" },
        { field: "endpoints", reason: "at most 20 endpoints can be created with a channel" },
        { field: "body", reason: "has a field this request does not accept" },
      ],
      draft,
    );
    expect(errorsFor(errors, "name")).toEqual(["must be 1 to 200 characters long"]);
    expect(errorsFor(errors, "labels")).toEqual([
      'label key "Tier" may contain only lowercase a-z',
    ]);
    expect(errorsFor(errors, endpointPath(second.key, "url"))).toEqual([
      "must not carry a user name",
      "is missing",
    ]);
    expect(errorsFor(errors, endpointPath(first.key, "name"))).toEqual([
      "must be 1 to 100 characters long",
    ]);
    expect(errorsFor(errors, endpointPath(second.key, "labels"))).toEqual([
      "at most 32 labels are allowed",
    ]);
    // No position in the reason: the server does not say which endpoint, so the section owns it.
    expect(errorsFor(errors, "endpoints")).toEqual([
      "no such auth profile",
      "at most 20 endpoints can be created with a channel",
    ]);
    expect(errorsFor(errors, FORM)).toEqual(["body: has a field this request does not accept"]);
  });

  it("keeps a position past the last endpoint on the section, with its words", () => {
    const errors = streamCreateErrors(
      [{ field: "endpoints.name", reason: "endpoint 7: is too long" }],
      filledDraft(),
    );
    expect(errorsFor(errors, "endpoints")).toEqual(["endpoint 7: is too long"]);
  });
});

describe("planStreamSave", () => {
  const saved = () => draftFromSaved(channel(), [endpoint(1), endpoint(2)]);

  it("sends nothing when nothing changed", () => {
    const base = saved();
    expect(planStreamSave(CHANNEL_ID, base, 3, saved())).toEqual([]);
  });

  it("sends only the fields that changed, each with the version that was read", () => {
    const base = saved();
    const draft = saved();
    draft.name = "Example Sports One";
    const [first, second] = draft.endpoints as [EndpointDraft, EndpointDraft];
    second.url = "https://cdn9.example.com/live/master.m3u8";
    second.enabled = false;
    second.authProfileId = PROFILE;
    expect(first.id).not.toBeNull();
    expect(planStreamSave(CHANNEL_ID, base, 3, draft)).toEqual([
      {
        kind: "update-channel",
        body: { version: 3, name: "Example Sports One" },
      },
      {
        kind: "update-endpoint",
        key: second.key,
        id: second.id,
        body: {
          version: 1,
          source: { kind: "static", url: "https://cdn9.example.com/live/master.m3u8" },
          auth_profile_id: PROFILE,
          enabled: false,
        },
      },
    ]);
  });

  it("sends a cleared auth profile as null, which the API reads as none", () => {
    const base = draftFromSaved(channel(), [endpoint(1, { auth_profile_id: PROFILE })]);
    const draft = draftFromSaved(channel(), [endpoint(1, { auth_profile_id: PROFILE })]);
    (draft.endpoints[0] as EndpointDraft).authProfileId = "";
    const [op] = planStreamSave(CHANNEL_ID, base, 3, draft);
    expect(op).toMatchObject({ kind: "update-endpoint", body: { auth_profile_id: null } });
  });

  it("deletes removed endpoints first and creates new ones last", () => {
    const base = saved();
    const draft = saved();
    const removed = draft.endpoints.shift() as EndpointDraft;
    const added: EndpointDraft = {
      ...newEndpoint(STANDARD, "primary"),
      url: "https://new.example.com/live/master.m3u8",
    };
    draft.endpoints.push(added);
    draft.labels = [labelRow("customer", "example-sports")];
    expect(planStreamSave(CHANNEL_ID, base, 3, draft)).toEqual([
      { kind: "update-channel", body: { version: 3, labels: { customer: "example-sports" } } },
      { kind: "delete-endpoint", key: removed.key, id: removed.id, version: 1 },
      {
        kind: "create-endpoint",
        key: added.key,
        body: {
          channel_id: CHANNEL_ID,
          name: "primary",
          labels: {},
          source: { kind: "static", url: "https://new.example.com/live/master.m3u8" },
          auth_profile_id: null,
          probe_profile_id: STANDARD,
          enabled: true,
        },
      },
    ]);
  });
});

describe("planStreamSave with renames", () => {
  /** Endpoints 1 to `count` as saved (primary, cdn-2, cdn-3...), and a copy to edit. */
  function stream(count: number) {
    const saved = Array.from({ length: count }, (_, index) => endpoint(index + 1));
    return { base: draftFromSaved(channel(), saved), draft: draftFromSaved(channel(), saved) };
  }

  /** Renames the draft's endpoints, each found by its saved name. */
  function rename(draft: StreamDraft, names: Record<string, string>) {
    for (const endpoint of draft.endpoints) {
      endpoint.name = names[endpoint.name] ?? endpoint.name;
    }
  }

  /** A plan at a glance: each request's endpoint by its saved name, and the name it sends. */
  function steps(base: StreamDraft, ops: readonly SaveOp[]): string[] {
    const saved = new Map(base.endpoints.map((endpoint) => [endpoint.id, endpoint.name]));
    return ops.map((op) => {
      if (op.kind === "update-channel") return "channel";
      if (op.kind === "delete-endpoint") return `delete ${saved.get(op.id)}`;
      if (op.kind === "create-endpoint") return `create ${op.body.name}`;
      const name = op.body.name === temporaryEndpointName(op.id) ? "(temporary)" : op.body.name;
      return `${saved.get(op.id)} -> ${name ?? "(same name)"}`;
    });
  }

  it("swaps two names through a temporary name, as neither plain rename can go first", () => {
    const { base, draft } = stream(2);
    rename(draft, { primary: "cdn-2", "cdn-2": "primary" });
    const [a, b] = draft.endpoints as [EndpointDraft, EndpointDraft];
    expect(planStreamSave(CHANNEL_ID, base, 3, draft)).toEqual([
      {
        kind: "update-endpoint",
        key: a.key,
        id: a.id,
        body: { version: 1, name: temporaryEndpointName(a.id ?? "") },
      },
      { kind: "update-endpoint", key: b.key, id: b.id, body: { version: 1, name: "primary" } },
      // Planned at the version read; it goes out at the version the first request returned.
      { kind: "update-endpoint", key: a.key, id: a.id, body: { version: 1, name: "cdn-2" } },
    ]);
  });

  it("breaks a ring of three renames with one temporary name", () => {
    const { base, draft } = stream(3);
    rename(draft, { primary: "cdn-2", "cdn-2": "cdn-3", "cdn-3": "primary" });
    expect(steps(base, planStreamSave(CHANNEL_ID, base, 3, draft))).toEqual([
      "primary -> (temporary)",
      "cdn-3 -> primary",
      "cdn-2 -> cdn-3",
      "primary -> cdn-2",
    ]);
  });

  it("frees each name of a chain before it is taken, ignoring case as the API does", () => {
    const { base, draft } = stream(3);
    rename(draft, { primary: "CDN-2", "cdn-2": "cdn-3", "cdn-3": "backup" });
    expect(steps(base, planStreamSave(CHANNEL_ID, base, 3, draft))).toEqual([
      "cdn-3 -> backup",
      "cdn-2 -> cdn-3",
      "primary -> CDN-2",
    ]);
  });

  it("renames into the name of a deleted endpoint and creates in the name it gave up", () => {
    const { base, draft } = stream(2);
    draft.endpoints.shift();
    rename(draft, { "cdn-2": "primary" });
    draft.endpoints.push({ ...newEndpoint(STANDARD, "cdn-2"), url: "https://new.example.com/a" });
    expect(steps(base, planStreamSave(CHANNEL_ID, base, 3, draft))).toEqual([
      "delete primary",
      "cdn-2 -> primary",
      "create cdn-2",
    ]);
  });

  it("changes the case of a name in one request", () => {
    const { base, draft } = stream(1);
    rename(draft, { primary: "Primary" });
    expect(steps(base, planStreamSave(CHANNEL_ID, base, 3, draft))).toEqual(["primary -> Primary"]);
  });

  it("keeps the form's order when the name taken is one nobody frees, for the API to refuse", () => {
    // The holder keeps its name: it changes something else, or only the case of its name.
    const holders: Partial<EndpointDraft>[] = [
      { url: "https://cdn9.example.com/live/master.m3u8" },
      { name: "CDN-2" },
    ];
    for (const holder of holders) {
      const { base, draft } = stream(2);
      rename(draft, { primary: "cdn-2" });
      Object.assign(draft.endpoints[1] as EndpointDraft, holder);
      expect(steps(base, planStreamSave(CHANNEL_ID, base, 3, draft))).toEqual([
        "primary -> cdn-2",
        `cdn-2 -> ${holder.name ?? "(same name)"}`,
      ]);
    }
  });

  it("finishes a swap that stopped on the temporary name when saved again", () => {
    const { base, draft } = stream(2);
    rename(draft, { primary: "cdn-2", "cdn-2": "primary" });
    const [a, b] = draft.endpoints as [EndpointDraft, EndpointDraft];
    const [park] = planStreamSave(CHANNEL_ID, base, 3, draft) as [SaveOp];
    // The temporary name lands, then the next request fails. A reload would show that name.
    const parkedName = temporaryEndpointName(a.id ?? "");
    let state = applySaved(
      { base, channelVersion: 3, draft },
      park,
      endpoint(1, { name: parkedName, version: 2 }),
    );

    const retry = planStreamSave(CHANNEL_ID, state.base, state.channelVersion, state.draft);
    expect(retry).toEqual([
      { kind: "update-endpoint", key: b.key, id: b.id, body: { version: 1, name: "primary" } },
      { kind: "update-endpoint", key: a.key, id: a.id, body: { version: 2, name: "cdn-2" } },
    ]);
    // Stopping again after that, only the last rename is left.
    state = applySaved(state, retry[0] as SaveOp, endpoint(2, { name: "primary", version: 2 }));
    expect(planStreamSave(CHANNEL_ID, state.base, state.channelVersion, state.draft)).toEqual([
      { kind: "update-endpoint", key: a.key, id: a.id, body: { version: 2, name: "cdn-2" } },
    ]);
  });

  it("sends an endpoint this save already wrote at the version that write returned", () => {
    const { base, draft } = stream(2);
    rename(draft, { primary: "cdn-2", "cdn-2": "primary" });
    const [park, other, last] = planStreamSave(CHANNEL_ID, base, 3, draft) as [
      SaveOp,
      SaveOp,
      SaveOp,
    ];
    const start = { base, channelVersion: 3, draft };
    expect(atSavedVersion(start, last)).toEqual(last);

    const parked = applySaved(
      start,
      park,
      endpoint(1, { name: temporaryEndpointName(endpoint(1).id), version: 2 }),
    );
    expect(atSavedVersion(parked, last)).toMatchObject({ body: { version: 2, name: "cdn-2" } });
    expect(atSavedVersion(parked, other)).toEqual(other);
  });

  it("makes temporary names within the API's rules that no operator would pick", () => {
    const id = endpoint(1).id;
    const name = temporaryEndpointName(id);
    expect(name).toContain(id);
    expect(name.trim()).toBe(name);
    // EndpointName: 1 to 100 characters, no control characters, unique ignoring case.
    expect([...name].length).toBeLessThanOrEqual(100);
    expect(/\p{Cc}/u.test(name)).toBe(false);
    expect(temporaryEndpointName(endpoint(2).id).toLowerCase()).not.toBe(name.toLowerCase());
  });
});

describe("mergeAfterConflict", () => {
  it("keeps every field the user changed and takes everything else from the latest version", () => {
    const base = draftFromSaved(channel(), [endpoint(1), endpoint(2)]);
    const draft = draftFromSaved(channel(), [endpoint(1), endpoint(2)]);
    draft.name = "Mine";
    (draft.endpoints[1] as EndpointDraft).url = "https://mine.example.com/live/master.m3u8";

    const latest = {
      channel: channel({ version: 4, labels: { customer: "example-sports", tier: "standard" } }),
      endpoints: [
        endpoint(1, { version: 2, enabled: false }),
        endpoint(2, { version: 5, name: "theirs" }),
      ],
    };
    const merged = mergeAfterConflict(base, draft, latest);

    expect(merged.base.name).toBe("Example Sports 1");
    expect(merged.channelVersion).toBe(4);
    expect(merged.draft.name).toBe("Mine");
    expect(merged.draft.labels.map((r) => [r.name, r.value])).toEqual([
      ["customer", "example-sports"],
      ["tier", "standard"],
    ]);
    const [first, second] = merged.draft.endpoints as [EndpointDraft, EndpointDraft];
    expect(first).toMatchObject({ enabled: false, version: 2 });
    expect(second).toMatchObject({
      name: "theirs",
      url: "https://mine.example.com/live/master.m3u8",
      version: 5,
    });
    expect(merged.notes).toEqual([]);
    // Saving again sends only the user's change, at the latest version.
    expect(planStreamSave(CHANNEL_ID, merged.base, merged.channelVersion, merged.draft)).toEqual([
      { kind: "update-channel", body: { version: 4, name: "Mine" } },
      {
        kind: "update-endpoint",
        key: second.key,
        id: second.id,
        body: {
          version: 5,
          source: { kind: "static", url: "https://mine.example.com/live/master.m3u8" },
        },
      },
    ]);
  });

  it("keeps new and removed endpoints, adds ones others created, and says what others deleted", () => {
    const base = draftFromSaved(channel(), [endpoint(1), endpoint(2)]);
    const draft = draftFromSaved(channel(), [endpoint(1), endpoint(2)]);
    draft.endpoints = draft.endpoints.filter((e) => e.name !== "primary");
    (draft.endpoints[0] as EndpointDraft).url = "https://edited.example.com/a.m3u8";
    const added = { ...newEndpoint(STANDARD, "mine"), url: "https://mine.example.com/a.m3u8" };
    draft.endpoints.push(added);

    const latest = {
      channel: channel({ version: 4 }),
      // Someone else deleted cdn-2 (which this user edited) and added cdn-3.
      endpoints: [endpoint(1, { version: 2 }), endpoint(3)],
    };
    const merged = mergeAfterConflict(base, draft, latest);

    expect(merged.draft.endpoints.map((e) => e.name)).toEqual(["mine", "cdn-3"]);
    expect(merged.notes).toEqual([
      "Endpoint cdn-2 was deleted by someone else, so your changes to it were dropped.",
    ]);
    const ops = planStreamSave(CHANNEL_ID, merged.base, merged.channelVersion, merged.draft);
    expect(ops.map((op) => op.kind)).toEqual(["delete-endpoint", "create-endpoint"]);
    expect(ops[0]).toMatchObject({ version: 2 });
  });
});
