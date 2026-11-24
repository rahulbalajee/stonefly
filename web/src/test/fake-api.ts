/**
 * An in-memory stand-in for the Stonefly API, used by component tests (through `fetchHandler`)
 * and by the browser tests (through Playwright's request routing), so both exercise the same
 * behaviour: versions that move on every write, 409 `version_conflict` on a stale version, 409
 * `conflict` for a taken name or a profile in use, problem documents with field errors, cursor
 * paging and label selectors.
 *
 * It mirrors the API's contract, not its every rule: validation covers what the console's tests
 * need (required names, the URL scheme and user info, label keys, allowed hosts), with the
 * server's own wording. Secret values are kept apart and never appear in a response, as on the
 * real server.
 *
 * Relative imports only: Playwright loads this file without the `@/` alias.
 */

import type {
  AuthProfile,
  Channel,
  CredentialInput,
  Endpoint,
  FieldError,
  Me,
  Permission,
  ProbeProfile,
} from "../api/client";

export interface FakeRequest {
  method: string;
  url: string;
  body: unknown;
}

export interface FakeResponse {
  status: number;
  body?: unknown;
}

export const ALL_PERMISSIONS: Permission[] = [
  "view_monitoring",
  "manage_monitoring",
  "manage_alerting",
  "administer",
  "channels:read",
  "channels:write",
  "auth_profiles:read",
  "auth_profiles:write",
];

export const DEV_USER: Me = {
  id: "01a207a3-912c-7465-9a1a-5b414ab296ea",
  tenant_id: "01a207a3-9111-7373-ae2c-b307d8157b77",
  email: "dev@stonefly.local",
  display_name: "Developer",
  role: "admin",
  permissions: ALL_PERMISSIONS,
  created_at: "2026-11-23T09:01:29.772254Z",
};

export const LIGHT_PROFILE_ID = "00000000-0000-0000-0000-000000000b01";
export const STANDARD_PROFILE_ID = "00000000-0000-0000-0000-000000000b02";
export const FULL_PROFILE_ID = "00000000-0000-0000-0000-000000000b03";

export const PROBE_PROFILES: ProbeProfile[] = [
  {
    id: LIGHT_PROFILE_ID,
    name: "light",
    kind: "light",
    builtin: true,
    description:
      "Top and bottom rendition, one segment a minute from the lowest. For fleet-wide coverage at the least CDN egress.",
    renditions: "top_and_bottom",
    segment_sampling: { mode: "lowest_every", interval_seconds: 60 },
  },
  {
    id: STANDARD_PROFILE_ID,
    name: "standard",
    kind: "standard",
    builtin: true,
    description: "Every rendition, one segment per rendition a minute, staggered. The default.",
    renditions: "all",
    segment_sampling: { mode: "each_rendition_every", interval_seconds: 60 },
  },
  {
    id: FULL_PROFILE_ID,
    name: "full",
    kind: "full",
    builtin: true,
    description: "Every rendition, every new segment. For premium events.",
    renditions: "all",
    segment_sampling: { mode: "every_new_segment" },
  },
];

const USER_INFO_REASON =
  "must not carry a user name or password; put credentials in an auth profile";
const HOST_NOT_ALLOWED =
  "the URL's host is not one of the auth profile's allowed_hosts, so its credential would be sent where it is not meant to go; add the host to the profile or use another profile";
const LABEL_KEY = /^[a-z0-9](?:[a-z0-9._/-]{0,61}[a-z0-9])?$/;
const API = "/api/v1";

interface Override {
  method: string;
  path: RegExp;
  response: FakeResponse;
}

const TITLES: Readonly<Record<number, string>> = {
  404: "Not Found",
  409: "Conflict",
  422: "Unprocessable Entity",
};

function problem(
  status: number,
  code: string,
  detail: string,
  errors?: FieldError[],
): FakeResponse {
  return {
    status,
    body: {
      type: "about:blank",
      title: TITLES[status] ?? "Error",
      status,
      code,
      detail,
      ...(errors === undefined ? {} : { errors }),
    },
  };
}

function validation(errors: FieldError[]): FakeResponse {
  return problem(
    422,
    "validation_failed",
    errors.map((e) => `${e.field}: ${e.reason}`).join("; "),
    errors,
  );
}

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null ? (value as Record<string, unknown>) : {};
}

function asStrings(value: unknown): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [key, entry] of Object.entries(asRecord(value))) {
    if (typeof entry === "string") out[key] = entry;
  }
  return out;
}

function hostMatches(host: string, pattern: string): boolean {
  if (pattern.startsWith("*.")) {
    return host.endsWith(pattern.slice(1)) && host.length > pattern.length - 1;
  }
  return host === pattern;
}

export class FakeApi {
  readonly channels = new Map<string, Channel>();
  readonly endpoints = new Map<string, Endpoint>();
  readonly authProfiles = new Map<string, AuthProfile>();
  /** What the fake was sent, secrets included, as a real server would receive them. */
  readonly storedSecrets = new Map<string, CredentialInput>();
  readonly requests: FakeRequest[] = [];
  /** Requests the fake had no answer for. A test should end with none. */
  readonly unhandled: FakeRequest[] = [];
  me: Me = DEV_USER;
  /** The most items a page holds. */
  pageSize = 200;

  private lastId = 0;
  private now = Date.parse("2027-01-15T08:00:00Z");
  private overrides: Override[] = [];

  /** Answers the next request matching `method` and `path` with `response`, once. */
  failNext(method: string, path: RegExp, response: FakeResponse): void {
    this.overrides.push({ method, path, response });
  }

  private id(prefix: string): string {
    this.lastId += 1;
    return `${prefix}-0000-4000-8000-${String(this.lastId).padStart(12, "0")}`;
  }

  private tick(): string {
    this.now += 1000;
    return new Date(this.now).toISOString().replace(".000Z", "Z");
  }

  // ---- seeding and other operators' changes, for tests -------------------------------------

  addAuthProfile(
    name: string,
    allowedHosts: string[],
    credential: CredentialInput = { kind: "static", bearer_token: "synthetic-seed-token" },
  ): AuthProfile {
    const at = this.tick();
    const profile: AuthProfile = {
      id: this.id("0000000a"),
      name,
      allowed_hosts: allowedHosts,
      credential: summarize(credential),
      version: 1,
      created_at: at,
      updated_at: at,
    };
    this.authProfiles.set(profile.id, profile);
    this.storedSecrets.set(profile.id, credential);
    return profile;
  }

  addChannel(
    name: string,
    labels: Record<string, string> = {},
    endpoints: { name: string; url: string; auth_profile_id?: string }[] = [],
  ): { channel: Channel; endpoints: Endpoint[] } {
    const at = this.tick();
    const channel: Channel = {
      id: this.id("0000000c"),
      name,
      labels,
      version: 1,
      created_at: at,
      updated_at: at,
    };
    this.channels.set(channel.id, channel);
    const created = endpoints.map((e) =>
      this.storeEndpoint(channel.id, {
        name: e.name,
        labels: {},
        source: { kind: "static", url: e.url },
        auth_profile_id: e.auth_profile_id ?? null,
        probe_profile_id: STANDARD_PROFILE_ID,
        enabled: true,
      }),
    );
    return { channel, endpoints: created };
  }

  /** Another operator saves the channel: its version moves on. */
  editChannel(id: string, changes: Partial<Pick<Channel, "name" | "labels">>): Channel {
    const current = this.channels.get(id);
    if (current === undefined) throw new Error(`no channel ${id}`);
    const next = { ...current, ...changes, version: current.version + 1, updated_at: this.tick() };
    this.channels.set(id, next);
    return next;
  }

  /** Another operator saves the endpoint: its version moves on. */
  editEndpoint(id: string, changes: Partial<Omit<Endpoint, "id" | "version">>): Endpoint {
    const current = this.endpoints.get(id);
    if (current === undefined) throw new Error(`no endpoint ${id}`);
    const next = { ...current, ...changes, version: current.version + 1, updated_at: this.tick() };
    this.endpoints.set(id, next);
    return next;
  }

  private storeEndpoint(channelId: string, input: Record<string, unknown>): Endpoint {
    const at = this.tick();
    const source = asRecord(input["source"]);
    const endpoint: Endpoint = {
      id: this.id("0000000e"),
      channel_id: channelId,
      name: String(input["name"]).trim(),
      labels: asStrings(input["labels"]),
      format: "hls",
      source: { kind: "static", url: String(source["url"] ?? "").trim() },
      auth_profile_id:
        typeof input["auth_profile_id"] === "string" ? input["auth_profile_id"] : null,
      probe_profile_id:
        typeof input["probe_profile_id"] === "string"
          ? input["probe_profile_id"]
          : STANDARD_PROFILE_ID,
      enabled: input["enabled"] !== false,
      version: 1,
      created_at: at,
      updated_at: at,
    };
    this.endpoints.set(endpoint.id, endpoint);
    return endpoint;
  }

  // ---- the API --------------------------------------------------------------------------------

  handle(request: FakeRequest): FakeResponse {
    this.requests.push(request);
    const url = new URL(request.url, "http://stonefly.test");
    const path = url.pathname;
    const overrideIndex = this.overrides.findIndex(
      (o) => o.method === request.method && o.path.test(path),
    );
    const override = this.overrides[overrideIndex];
    if (override !== undefined) {
      this.overrides.splice(overrideIndex, 1);
      return override.response;
    }
    const response = this.route(request.method, path, url.searchParams, request.body);
    if (response === undefined) {
      this.unhandled.push(request);
      return problem(404, "not_found", `the fake API has no answer for ${request.method} ${path}`);
    }
    return response;
  }

  private route(
    method: string,
    path: string,
    query: URLSearchParams,
    body: unknown,
  ): FakeResponse | undefined {
    if (method === "GET" && path === `${API}/me`) return { status: 200, body: this.me };
    if (method === "GET" && path === `${API}/probe-profiles`) {
      return { status: 200, body: PROBE_PROFILES };
    }

    if (path === `${API}/channels`) {
      if (method === "GET") return this.listChannels(query);
      if (method === "POST") return this.createChannel(asRecord(body));
    }
    const channel = new RegExp(`^${API}/channels/([^/]+)$`).exec(path)?.[1];
    if (channel !== undefined) {
      if (method === "GET") return this.getOne(this.channels, channel, "channel");
      if (method === "PATCH") return this.updateChannel(channel, asRecord(body));
      if (method === "DELETE") return this.deleteChannel(channel, query);
    }

    if (path === `${API}/endpoints`) {
      if (method === "GET") return this.listEndpoints(query);
      if (method === "POST") return this.createEndpoint(asRecord(body));
    }
    const endpoint = new RegExp(`^${API}/endpoints/([^/]+)$`).exec(path)?.[1];
    if (endpoint !== undefined) {
      if (method === "GET") return this.getOne(this.endpoints, endpoint, "endpoint");
      if (method === "PATCH") return this.updateEndpoint(endpoint, asRecord(body));
      if (method === "DELETE") return this.deleteEndpoint(endpoint, query);
    }

    if (path === `${API}/auth-profiles`) {
      if (method === "GET") return this.page([...this.authProfiles.values()], query);
      if (method === "POST") return this.createAuthProfile(asRecord(body));
    }
    const profile = new RegExp(`^${API}/auth-profiles/([^/]+)$`).exec(path)?.[1];
    if (profile !== undefined) {
      if (method === "GET") return this.getOne(this.authProfiles, profile, "auth profile");
      if (method === "PATCH") return this.updateAuthProfile(profile, asRecord(body));
      if (method === "DELETE") return this.deleteAuthProfile(profile, query);
    }
    return undefined;
  }

  private getOne<T>(map: Map<string, T>, id: string, entity: string): FakeResponse {
    const found = map.get(id);
    return found === undefined
      ? problem(404, "not_found", `${entity} not found`)
      : { status: 200, body: found };
  }

  /**
   * Cursor paging: the cursor is the index of the next item, opaque to the client. `pageSize`
   * caps the page whatever `limit` asks for, so tests can page through a few items.
   */
  private page<T>(items: T[], query: URLSearchParams): FakeResponse {
    const limit = Math.min(Number(query.get("limit") ?? this.pageSize), this.pageSize);
    const start = Number(query.get("cursor") ?? 0);
    const slice = items.slice(start, start + limit);
    const next = start + limit < items.length ? String(start + limit) : null;
    return { status: 200, body: { items: slice, next_cursor: next } };
  }

  private selector(
    raw: string | null,
  ): { terms: Record<string, string> } | { refused: FakeResponse } {
    const terms: Record<string, string> = {};
    if (raw === null || raw.trim() === "") return { terms };
    for (const term of raw.split(",")) {
      const [key, value, extra] = term.split("=");
      if (key === undefined || value === undefined || extra !== undefined) {
        return {
          refused: validation([
            {
              field: "labels",
              reason: "every selector term must be key=value, for example tier=premium",
            },
          ]),
        };
      }
      terms[key.trim()] = value.trim();
    }
    return { terms };
  }

  private listChannels(query: URLSearchParams): FakeResponse {
    const selected = this.selector(query.get("labels"));
    if ("refused" in selected) return selected.refused;
    const items = [...this.channels.values()].filter((c) =>
      Object.entries(selected.terms).every(([k, v]) => c.labels[k] === v),
    );
    return this.page(items, query);
  }

  private listEndpoints(query: URLSearchParams): FakeResponse {
    const channelId = query.get("channel_id");
    const profileId = query.get("auth_profile_id");
    const items = [...this.endpoints.values()].filter(
      (e) =>
        (channelId === null || e.channel_id === channelId) &&
        (profileId === null || e.auth_profile_id === profileId),
    );
    return this.page(items, query);
  }

  private checkLabels(field: string, labels: unknown, errors: FieldError[], prefix = ""): void {
    for (const key of Object.keys(asRecord(labels))) {
      if (!LABEL_KEY.test(key)) {
        errors.push({
          field,
          reason: `${prefix}label key ${JSON.stringify(key)} may contain only lowercase a-z, 0-9, '.', '_', '-' and '/'`,
        });
      }
    }
  }

  /** The rules of one endpoint body, as `[field, reason]` with the endpoint's own field names. */
  private endpointProblems(input: Record<string, unknown>): FieldError[] {
    const errors: FieldError[] = [];
    if ("name" in input) {
      const name = String(input["name"] ?? "").trim();
      if (name.length < 1 || name.length > 100) {
        errors.push({ field: "name", reason: "must be 1 to 100 characters long" });
      }
    }
    this.checkLabels("labels", input["labels"], errors);
    if ("source" in input) {
      const url = String(asRecord(input["source"])["url"] ?? "").trim();
      let parsed: URL | undefined;
      try {
        parsed = new URL(url);
      } catch {
        errors.push({ field: "source.url", reason: "must be an absolute http or https URL" });
      }
      if (parsed !== undefined && parsed.protocol !== "http:" && parsed.protocol !== "https:") {
        errors.push({ field: "source.url", reason: "must use http or https" });
      }
      if (parsed !== undefined && (parsed.username !== "" || parsed.password !== "")) {
        errors.push({ field: "source.url", reason: USER_INFO_REASON });
      }
    }
    return errors;
  }

  /** Whether the endpoint's URL host is one its auth profile may send the credential to. */
  private hostAllowed(url: string, authProfileId: unknown): boolean {
    if (typeof authProfileId !== "string") return true;
    const profile = this.authProfiles.get(authProfileId);
    if (profile === undefined) return true;
    try {
      const host = new URL(url).hostname;
      return profile.allowed_hosts.some((pattern) => hostMatches(host, pattern));
    } catch {
      return true;
    }
  }

  private nameTaken(name: string, except?: string): boolean {
    const wanted = name.trim().toLowerCase();
    return [...this.channels.values()].some(
      (c) => c.id !== except && c.name.toLowerCase() === wanted,
    );
  }

  private createChannel(body: Record<string, unknown>): FakeResponse {
    const errors: FieldError[] = [];
    const name = String(body["name"] ?? "").trim();
    if (name.length < 1 || name.length > 200) {
      errors.push({ field: "name", reason: "must be 1 to 200 characters long" });
    }
    this.checkLabels("labels", body["labels"], errors);
    const endpoints = Array.isArray(body["endpoints"]) ? body["endpoints"].map(asRecord) : [];
    endpoints.forEach((input, index) => {
      for (const e of this.endpointProblems({ name: "", source: {}, ...input })) {
        errors.push({
          field: `endpoints.${e.field}`,
          reason: `endpoint ${index + 1}: ${e.reason}`,
        });
      }
    });
    if (errors.length > 0) return validation(errors);
    for (const [index, input] of endpoints.entries()) {
      const url = String(asRecord(input["source"])["url"] ?? "");
      if (!this.hostAllowed(url, input["auth_profile_id"])) {
        return validation([
          { field: "endpoints.source.url", reason: `endpoint ${index + 1}: ${HOST_NOT_ALLOWED}` },
        ]);
      }
    }
    if (this.nameTaken(name)) {
      return problem(409, "conflict", `a channel named ${JSON.stringify(name)} already exists`);
    }
    const created = this.addChannel(name, asStrings(body["labels"]));
    for (const input of endpoints) this.storeEndpoint(created.channel.id, input);
    return { status: 201, body: created.channel };
  }

  private stale(
    current: { version: number },
    sent: unknown,
    entity: string,
  ): FakeResponse | undefined {
    return Number(sent) === current.version
      ? undefined
      : problem(
          409,
          "version_conflict",
          `the ${entity} was changed since you read it (version ${current.version} is current); reload it and try again`,
        );
  }

  private updateChannel(id: string, body: Record<string, unknown>): FakeResponse {
    const current = this.channels.get(id);
    if (current === undefined) return problem(404, "not_found", "channel not found");
    const errors: FieldError[] = [];
    if (typeof body["name"] === "string") {
      const name = body["name"].trim();
      if (name.length < 1 || name.length > 200) {
        errors.push({ field: "name", reason: "must be 1 to 200 characters long" });
      }
    }
    this.checkLabels("labels", body["labels"], errors);
    if (errors.length > 0) return validation(errors);
    const conflict = this.stale(current, body["version"], "channel");
    if (conflict !== undefined) return conflict;
    const name = typeof body["name"] === "string" ? body["name"].trim() : current.name;
    if (this.nameTaken(name, id)) {
      return problem(409, "conflict", `a channel named ${JSON.stringify(name)} already exists`);
    }
    const next: Channel = {
      ...current,
      name,
      labels: body["labels"] === undefined ? current.labels : asStrings(body["labels"]),
      version: current.version + 1,
      updated_at: this.tick(),
    };
    this.channels.set(id, next);
    return { status: 200, body: next };
  }

  private deleteChannel(id: string, query: URLSearchParams): FakeResponse {
    const current = this.channels.get(id);
    if (current === undefined) return problem(404, "not_found", "channel not found");
    const conflict = this.stale(current, query.get("version"), "channel");
    if (conflict !== undefined) return conflict;
    this.channels.delete(id);
    for (const [endpointId, endpoint] of this.endpoints) {
      if (endpoint.channel_id === id) this.endpoints.delete(endpointId);
    }
    return { status: 204 };
  }

  private endpointNameTaken(channelId: string, name: string, except?: string): boolean {
    const wanted = name.trim().toLowerCase();
    return [...this.endpoints.values()].some(
      (e) => e.channel_id === channelId && e.id !== except && e.name.toLowerCase() === wanted,
    );
  }

  private createEndpoint(body: Record<string, unknown>): FakeResponse {
    const channelId = String(body["channel_id"] ?? "");
    const errors = this.endpointProblems({ name: "", source: {}, ...body });
    if (!this.channels.has(channelId))
      errors.push({ field: "channel_id", reason: "no such channel" });
    if (errors.length > 0) return validation(errors);
    const url = String(asRecord(body["source"])["url"] ?? "");
    if (!this.hostAllowed(url, body["auth_profile_id"])) {
      return validation([{ field: "source.url", reason: HOST_NOT_ALLOWED }]);
    }
    const name = String(body["name"]);
    if (this.endpointNameTaken(channelId, name)) {
      return problem(
        409,
        "conflict",
        `an endpoint named ${JSON.stringify(name.trim())} already exists in this channel`,
      );
    }
    return { status: 201, body: this.storeEndpoint(channelId, body) };
  }

  private updateEndpoint(id: string, body: Record<string, unknown>): FakeResponse {
    const current = this.endpoints.get(id);
    if (current === undefined) return problem(404, "not_found", "endpoint not found");
    const errors = this.endpointProblems(body);
    if (errors.length > 0) return validation(errors);
    const conflict = this.stale(current, body["version"], "endpoint");
    if (conflict !== undefined) return conflict;
    const source = body["source"] === undefined ? current.source : asRecord(body["source"]);
    const authProfileId =
      body["auth_profile_id"] === undefined ? current.auth_profile_id : body["auth_profile_id"];
    if (!this.hostAllowed(String(source["url"]), authProfileId)) {
      return validation([{ field: "source.url", reason: HOST_NOT_ALLOWED }]);
    }
    const name = typeof body["name"] === "string" ? body["name"].trim() : current.name;
    if (this.endpointNameTaken(current.channel_id, name, id)) {
      return problem(
        409,
        "conflict",
        `an endpoint named ${JSON.stringify(name)} already exists in this channel`,
      );
    }
    const next: Endpoint = {
      ...current,
      name,
      labels: body["labels"] === undefined ? current.labels : asStrings(body["labels"]),
      source: { kind: "static", url: String(source["url"]).trim() },
      auth_profile_id: typeof authProfileId === "string" ? authProfileId : null,
      probe_profile_id:
        typeof body["probe_profile_id"] === "string"
          ? body["probe_profile_id"]
          : current.probe_profile_id,
      enabled: typeof body["enabled"] === "boolean" ? body["enabled"] : current.enabled,
      version: current.version + 1,
      updated_at: this.tick(),
    };
    this.endpoints.set(id, next);
    return { status: 200, body: next };
  }

  private deleteEndpoint(id: string, query: URLSearchParams): FakeResponse {
    const current = this.endpoints.get(id);
    if (current === undefined) return problem(404, "not_found", "endpoint not found");
    const conflict = this.stale(current, query.get("version"), "endpoint");
    if (conflict !== undefined) return conflict;
    this.endpoints.delete(id);
    return { status: 204 };
  }

  private profileProblems(body: Record<string, unknown>, creating: boolean): FieldError[] {
    const errors: FieldError[] = [];
    if (creating || "name" in body) {
      const name = String(body["name"] ?? "").trim();
      if (name.length < 1 || name.length > 100) {
        errors.push({ field: "name", reason: "must be 1 to 100 characters long" });
      }
    }
    if (creating || Array.isArray(body["allowed_hosts"])) {
      const hosts = Array.isArray(body["allowed_hosts"]) ? body["allowed_hosts"] : [];
      if (hosts.length === 0) {
        errors.push({ field: "allowed_hosts", reason: "must list 1 to 50 hosts" });
      }
      hosts.forEach((host, index) => {
        if (typeof host !== "string" || /\s|\/|:/.test(host) || host === "") {
          errors.push({
            field: "allowed_hosts",
            reason: `host ${index + 1}: must be a host name, an IPv4 address or *. and a domain`,
          });
        }
      });
    }
    if (creating || body["credential"] !== undefined) {
      const credential = asRecord(body["credential"]);
      const headers = Object.keys(asRecord(credential["headers"]));
      headers.forEach((name, index) => {
        if (!/^[!#$%&'*+.^_`|~0-9A-Za-z-]{1,128}$/.test(name)) {
          errors.push({
            field: "credential.headers",
            reason: `header ${index + 1}: the name must be an HTTP token of 1 to 128 letters, digits and !#$%&'*+-.^_\`|~`,
          });
        }
      });
      const total =
        headers.length +
        Object.keys(asRecord(credential["query_parameters"])).length +
        Object.keys(asRecord(credential["cookies"])).length +
        (typeof credential["bearer_token"] === "string" ? 1 : 0);
      if (total === 0) {
        errors.push({ field: "credential", reason: "must set at least one value" });
      }
    }
    return errors;
  }

  private profileNameTaken(name: string, except?: string): boolean {
    const wanted = name.trim().toLowerCase();
    return [...this.authProfiles.values()].some(
      (p) => p.id !== except && p.name.toLowerCase() === wanted,
    );
  }

  private createAuthProfile(body: Record<string, unknown>): FakeResponse {
    const errors = this.profileProblems(body, true);
    if (errors.length > 0) return validation(errors);
    const name = String(body["name"]).trim();
    if (this.profileNameTaken(name)) {
      return problem(
        409,
        "conflict",
        `a auth profile named ${JSON.stringify(name)} already exists`,
      );
    }
    const profile = this.addAuthProfile(
      name,
      (body["allowed_hosts"] as string[]).map((h) => h.trim()),
      body["credential"] as CredentialInput,
    );
    return { status: 201, body: profile };
  }

  private updateAuthProfile(id: string, body: Record<string, unknown>): FakeResponse {
    const current = this.authProfiles.get(id);
    if (current === undefined) return problem(404, "not_found", "auth profile not found");
    const errors = this.profileProblems(body, false);
    if (errors.length > 0) return validation(errors);
    const conflict = this.stale(current, body["version"], "auth profile");
    if (conflict !== undefined) return conflict;
    const name = typeof body["name"] === "string" ? body["name"].trim() : current.name;
    if (this.profileNameTaken(name, id)) {
      return problem(
        409,
        "conflict",
        `a auth profile named ${JSON.stringify(name)} already exists`,
      );
    }
    const hosts = Array.isArray(body["allowed_hosts"])
      ? (body["allowed_hosts"] as string[]).map((h) => h.trim())
      : current.allowed_hosts;
    const users = [...this.endpoints.values()].filter((e) => e.auth_profile_id === id);
    const outside = users.filter((e) => {
      const host = new URL(e.source.url).hostname;
      return !hosts.some((pattern) => hostMatches(host, pattern));
    });
    if (outside.length > 0) {
      return problem(
        409,
        "conflict",
        `${outside.length} endpoint${outside.length === 1 ? "" : "s"} of this auth profile use${outside.length === 1 ? "s" : ""} a host the new allowed_hosts leave out; change their URL or profile first (the endpoints list filters by auth_profile_id)`,
      );
    }
    const credential = body["credential"] as CredentialInput | undefined;
    if (credential !== undefined) this.storedSecrets.set(id, credential);
    const next: AuthProfile = {
      ...current,
      name,
      allowed_hosts: hosts,
      credential: credential === undefined ? current.credential : summarize(credential),
      version: current.version + 1,
      updated_at: this.tick(),
    };
    this.authProfiles.set(id, next);
    return { status: 200, body: next };
  }

  private deleteAuthProfile(id: string, query: URLSearchParams): FakeResponse {
    const current = this.authProfiles.get(id);
    if (current === undefined) return problem(404, "not_found", "auth profile not found");
    const conflict = this.stale(current, query.get("version"), "auth profile");
    if (conflict !== undefined) return conflict;
    const users = [...this.endpoints.values()].filter((e) => e.auth_profile_id === id).length;
    if (users > 0) {
      return problem(
        409,
        "conflict",
        `the auth profile is used by ${users} endpoint${users === 1 ? "" : "s"}; point them elsewhere first (the endpoints list filters by auth_profile_id)`,
      );
    }
    this.authProfiles.delete(id);
    this.storedSecrets.delete(id);
    return { status: 204 };
  }
}

/** What a credential sets, without any value: the only form the API ever returns. */
function summarize(credential: CredentialInput): AuthProfile["credential"] {
  return {
    kind: "static",
    header_names: Object.keys(credential.headers ?? {}).map((name) => name.toLowerCase()),
    query_parameter_names: Object.keys(credential.query_parameters ?? {}),
    cookie_names: Object.keys(credential.cookies ?? {}),
    bearer_token_set: typeof credential.bearer_token === "string",
  };
}

/** The fake as a `fetch`, for `createApiClient` in component tests. */
export function fetchHandler(fake: FakeApi): (request: Request) => Promise<Response> {
  return async (request) => {
    const text = await request.text();
    const response = fake.handle({
      method: request.method,
      url: request.url,
      body: text === "" ? undefined : JSON.parse(text),
    });
    return toResponse(response);
  };
}

export function toResponse({ status, body }: FakeResponse): Response {
  if (body === undefined) {
    return new Response(null, { status });
  }
  const contentType = status >= 400 ? "application/problem+json" : "application/json";
  return new Response(JSON.stringify(body), { status, headers: { "content-type": contentType } });
}
