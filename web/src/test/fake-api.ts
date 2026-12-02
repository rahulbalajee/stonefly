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
  Agent,
  AuthProfile,
  Channel,
  ChannelOverview,
  Check,
  CredentialInput,
  Endpoint,
  FieldError,
  Me,
  Permission,
  Poll,
  ProbeProfile,
  ProbeTest,
  ProbeTestResult,
  RequestRecord,
  Sample,
  Status,
  StatusChange,
  StatusChangeEvent,
  TimelineCell,
  TimelineResolution,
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

/** An event of the live stream, as the server would send it. */
export interface FakeEvent {
  type: "ready" | "status" | "channel" | "heartbeat" | "resync" | "closed";
  /** The SSE id; none on a resumed stream's `ready` and on `closed`. */
  id?: string;
  data: unknown;
}

/** What the fake knows of an endpoint's health, as ingestion would have judged it. */
export interface FakeEndpointHealth {
  status: Status;
  reason: string;
  since: string | null;
  version: number;
  checks: Check[];
  lagMs: number | null;
  speedRatio: number | null;
  /** The last hour, a status per minute, oldest first. */
  strip: (Status | null)[];
}

const STRIP_MINUTES = 60;
/** The newest minutes of a strip, counted from raw rounds and still open. */
const PROVISIONAL_MINUTES = 5;
/** The server sends a heartbeat after every 15 quiet seconds (ADR 0017). */
const HEARTBEAT_MS = 15_000;
/**
 * Where the fake's own clock starts. It only moves forward, a second per write and a
 * heartbeat's gap per heartbeat, so a browser test that sets the page's clock here sees the
 * same moments the fake reports.
 */
export const FAKE_EPOCH = "2027-01-15T08:00:00Z";
const RANK: Readonly<Record<Status, number>> = { unknown: 0, up: 1, degraded: 2, down: 3 };
export const STATUS_NAMES: readonly Status[] = ["up", "degraded", "down", "unknown"];

/**
 * How many of an endpoint's checks are active advisories, as the server counts them for the
 * overview: of `advisory` severity, warning or failing.
 */
function activeAdvisories(checks: readonly Check[]): number {
  return checks.filter(
    (check) => check.severity === "advisory" && (check.level === "warn" || check.level === "fail"),
  ).length;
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
  "probe_tests:run",
  "agents:read",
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
    version: 1,
    check_severities: {},
  },
  {
    id: STANDARD_PROFILE_ID,
    name: "standard",
    kind: "standard",
    builtin: true,
    description: "Every rendition, one segment per rendition a minute, staggered. The default.",
    renditions: "all",
    segment_sampling: { mode: "each_rendition_every", interval_seconds: 60 },
    version: 1,
    check_severities: {},
  },
  {
    id: FULL_PROFILE_ID,
    name: "full",
    kind: "full",
    builtin: true,
    description: "Every rendition, every new segment. For premium events.",
    renditions: "all",
    segment_sampling: { mode: "every_new_segment" },
    version: 1,
    check_severities: {},
  },
];

const USER_INFO_REASON =
  "must not carry a user name or password; put credentials in an auth profile";
const HOST_NOT_ALLOWED =
  "the URL's host is not one of the auth profile's allowed_hosts, so its credential would be sent where it is not meant to go; add the host to the profile or use another profile";
const LABEL_KEY = /^[a-z0-9](?:[a-z0-9._/-]{0,61}[a-z0-9])?$/;
const API = "/api/v1";
/** What the server's redaction puts where a secret was. */
const REDACTED = "REDACTED";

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
  /** The built-ins first, then the tenant's own in the order they were added, as listed. */
  readonly probeProfiles: ProbeProfile[] = [...PROBE_PROFILES];
  /** What the fake was sent, secrets included, as a real server would receive them. */
  readonly storedSecrets = new Map<string, CredentialInput>();
  readonly requests: FakeRequest[] = [];
  /** Requests the fake had no answer for. A test should end with none. */
  readonly unhandled: FakeRequest[] = [];
  me: Me = DEV_USER;
  /** The most items a page holds. */
  pageSize = 200;
  /** Each endpoint's health; a new endpoint starts unknown, as on the server. */
  readonly health = new Map<string, FakeEndpointHealth>();
  readonly channelHealth = new Map<
    string,
    { status: Status; since: string | null; version: number }
  >();
  /** Every recorded status change, oldest first. */
  readonly changes: StatusChange[] = [];
  /** Each endpoint's reload rounds and segment downloads, oldest first. */
  readonly polls = new Map<string, Poll[]>();
  readonly samples = new Map<string, Sample[]>();
  /** Timeline cells a test sets, by endpoint and resolution; minutes default to the strip. */
  readonly timelines = new Map<string, Partial<Record<TimelineResolution, TimelineCell[]>>>();
  /** Registered agents, in registration order. */
  readonly agents: Agent[] = [];
  /** Probe tests by id; each read moves one along: pending, running, completed. */
  readonly probeTests = new Map<string, ProbeTest>();
  /** Tests a tenant may have waiting or running at once, as on the server. */
  openProbeTestLimit = 10;
  /** What an agent finds at a URL, or "expire" when no agent picks the test up. */
  probeTestOutcome: (url: string) => ProbeTestResult | "expire" = exampleProbeTestResult;
  /** How far the minute rollup is behind, in ms (normally 2 to 3.5 min); null before its first pass. */
  rollupLagMs: number | null = 200_000;

  private lastId = 0;
  private lastEventId = 0;
  private now = Date.parse(FAKE_EPOCH);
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
    return this.stamp();
  }

  private stamp(at = this.now): string {
    return new Date(at).toISOString().replace(".000Z", "Z");
  }

  private nextEventId(): string {
    this.lastEventId += 1;
    return `01950000-0000-7000-8000-${String(this.lastEventId).padStart(12, "0")}`;
  }

  // ---- health, as ingestion judges it --------------------------------------------------------

  healthOf(endpointId: string): FakeEndpointHealth {
    let health = this.health.get(endpointId);
    if (health === undefined) {
      health = {
        status: "unknown",
        reason: "no read yet",
        since: null,
        version: 1,
        checks: [],
        lagMs: null,
        speedRatio: null,
        strip: new Array<Status | null>(STRIP_MINUTES).fill(null),
      };
      this.health.set(endpointId, health);
    }
    return health;
  }

  private channelHealthOf(channelId: string) {
    let health = this.channelHealth.get(channelId);
    if (health === undefined) {
      health = { status: "unknown" as Status, since: null, version: 1 };
      this.channelHealth.set(channelId, health);
    }
    return health;
  }

  private channelEndpoints(channelId: string): Endpoint[] {
    return [...this.endpoints.values()].filter((e) => e.channel_id === channelId);
  }

  /** The worst endpoint explains the channel; the first of equals wins, as on the server. */
  private worst(channelId: string): Endpoint | undefined {
    let worst: Endpoint | undefined;
    for (const endpoint of this.channelEndpoints(channelId)) {
      if (
        worst === undefined ||
        RANK[this.healthOf(endpoint.id).status] > RANK[this.healthOf(worst.id).status]
      ) {
        worst = endpoint;
      }
    }
    return worst;
  }

  /** A channel takes its worst endpoint's status; its version moves when that moves. */
  private judgeChannel(channelId: string) {
    const current = this.channelHealthOf(channelId);
    const worst = this.worst(channelId);
    const status = worst === undefined ? "unknown" : this.healthOf(worst.id).status;
    if (status === current.status) return current;
    const next = { status, since: this.stamp(), version: current.version + 1 };
    this.channelHealth.set(channelId, next);
    return next;
  }

  /**
   * Ingestion judges an endpoint: its health moves on, the change is recorded, and the
   * returned event is what the live stream sends about it.
   */
  setStatus(
    endpointId: string,
    status: Status,
    reason: string,
    extra: Partial<Pick<FakeEndpointHealth, "checks" | "lagMs" | "speedRatio" | "strip">> = {},
  ): FakeEvent {
    const endpoint = this.endpoints.get(endpointId);
    if (endpoint === undefined) throw new Error(`no endpoint ${endpointId}`);
    const before = this.healthOf(endpointId);
    const at = this.tick();
    const next: FakeEndpointHealth = {
      ...before,
      ...extra,
      status,
      reason,
      since: before.status === status ? before.since : at,
      version: before.version + 1,
    };
    this.health.set(endpointId, next);
    const channel = this.judgeChannel(endpoint.channel_id);
    const change: StatusChange = {
      id: this.nextEventId(),
      endpoint_id: endpointId,
      channel_id: endpoint.channel_id,
      from: before.status,
      to: status,
      at,
      reason,
      source: "ingest",
      recorded_at: at,
    };
    this.changes.push(change);
    const data: StatusChangeEvent = {
      ...change,
      endpoint: { status, reason, since: next.since, version: next.version },
      channel: { status: channel.status, since: channel.since, version: channel.version },
    };
    return { type: "status", id: change.id, data };
  }

  /** What reads show that moves without a status change: strips, lag, speed, checks. */
  setHealth(
    endpointId: string,
    changes: Partial<Pick<FakeEndpointHealth, "checks" | "lagMs" | "speedRatio" | "strip">>,
  ): void {
    this.health.set(endpointId, { ...this.healthOf(endpointId), ...changes });
  }

  /**
   * A heartbeat, a heartbeat's gap after the fake's last moment: the server has heard every
   * change up to then. Each is newer than the last and than any stream's `ready`, which
   * takes the fake's clock too (`serverTime`), so a heartbeat always proves the page live,
   * whatever date the test runs on.
   */
  heartbeat(): FakeEvent {
    this.now += HEARTBEAT_MS;
    return { type: "heartbeat", id: this.nextEventId(), data: { live_as_of: this.stamp() } };
  }

  /** The fake server's clock now, RFC 3339: what a new stream's `ready` says as `live_from`. */
  serverTime(): string {
    return this.stamp();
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

  /** A probe profile of the tenant's own: a built-in kind's probing, judged by the defaults. */
  addProbeProfile(name: string, kind: ProbeProfile["kind"] = "standard"): ProbeProfile {
    const builtin = PROBE_PROFILES.find((profile) => profile.kind === kind);
    if (builtin === undefined) throw new Error(`no built-in probe profile of kind ${kind}`);
    const profile: ProbeProfile = {
      ...builtin,
      id: this.id("0000000b"),
      name,
      description: "",
      builtin: false,
    };
    this.probeProfiles.push(profile);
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
      return this.page(this.probeProfiles, query);
    }
    if (method === "GET" && path === `${API}/status`) return this.statusOverview(query);
    const channelStatus = new RegExp(`^${API}/channels/([^/]+)/status$`).exec(path)?.[1];
    if (method === "GET" && channelStatus !== undefined) return this.channelStatus(channelStatus);
    const history = new RegExp(
      `^${API}/endpoints/([^/]+)/(status|timeline|status-changes|polls|samples)$`,
    ).exec(path);
    if (method === "GET" && history?.[1] !== undefined) {
      return this.endpointHistory(history[1], history[2] ?? "", query);
    }

    if (method === "GET" && path === `${API}/agents`) return this.listAgents(query);
    if (method === "POST" && path === `${API}/probe-tests`)
      return this.startProbeTest(asRecord(body));
    const probeTest = new RegExp(`^${API}/probe-tests/([^/]+)$`).exec(path)?.[1];
    if (method === "GET" && probeTest !== undefined) return this.readProbeTest(probeTest);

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
    const fullUrl = new RegExp(`^${API}/endpoints/([^/]+)/full-url$`).exec(path)?.[1];
    if (method === "POST" && fullUrl !== undefined) return this.fillUrl(fullUrl, asRecord(body));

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
   * `POST /endpoints/{id}/full-url`, in short: each `REDACTED` comes back from the endpoint's
   * URL at the same place (a path segment at its position, a query value by its name), on the
   * endpoint's origin only. The server's rules are stricter (`fill_url`); the console needs
   * only the shape of its answers and refusals.
   */
  private fillUrl(id: string, body: Record<string, unknown>): FakeResponse {
    const endpoint = this.endpoints.get(id);
    if (endpoint === undefined) return problem(404, "not_found", "endpoint not found");
    const refuse = (reason: string) => validation([{ field: "url", reason }]);
    let shown: URL;
    try {
      shown = new URL(String(body["url"] ?? ""));
    } catch {
      return refuse("is not a URL");
    }
    const theirs = new URL(endpoint.source.url);
    if (shown.origin !== theirs.origin) {
      return refuse(
        "is not on the scheme, host and port of the endpoint's URL, so none of its pieces come from there",
      );
    }
    const own = theirs.pathname.split("/");
    const segments = shown.pathname.split("/");
    for (const [at, segment] of segments.entries()) {
      if (!segment.includes(REDACTED)) continue;
      const piece = own[at];
      if (piece === undefined) {
        return refuse(
          `has a redacted piece in path segment ${at} that does not line up with the endpoint's URL`,
        );
      }
      segments[at] = piece;
    }
    const query = [...shown.searchParams];
    for (const [at, [name, value]] of query.entries()) {
      if (value !== REDACTED) continue;
      const piece = theirs.searchParams.get(name);
      if (piece === null) {
        return refuse(
          `has a redacted value in query parameter ${at + 1} that the endpoint's URL does not carry`,
        );
      }
      query[at] = [name, piece];
    }
    const filled = new URL(shown);
    filled.pathname = segments.join("/");
    filled.search = new URLSearchParams(query).toString();
    return { status: 200, body: { url: filled.toString() } };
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

  private channelOverview(channel: Channel): ChannelOverview {
    const health = this.judgeChannel(channel.id);
    const endpoints = this.channelEndpoints(channel.id).map((endpoint) => {
      const h = this.healthOf(endpoint.id);
      return {
        id: endpoint.id,
        name: endpoint.name,
        enabled: endpoint.enabled,
        status: h.status,
        reason: h.reason,
        since: h.since,
        version: h.version,
        strip: h.strip,
        live_edge_lag_ms: h.lagMs,
        speed_ratio: h.speedRatio,
        advisory_count: activeAdvisories(h.checks),
      };
    });
    const worst = this.worst(channel.id);
    return {
      id: channel.id,
      name: channel.name,
      labels: channel.labels,
      status: health.status,
      since: health.since,
      version: health.version,
      reason:
        worst === undefined ? "no endpoints" : `${worst.name}: ${this.healthOf(worst.id).reason}`,
      advisory_count: endpoints.reduce((sum, e) => sum + e.advisory_count, 0),
      endpoints,
    };
  }

  /** `GET /status`: counts over the label filter only, so they can serve as status filters. */
  private statusOverview(query: URLSearchParams): FakeResponse {
    const selected = this.selector(query.get("labels"));
    if ("refused" in selected) return selected.refused;
    const raw = query.get("status") ?? "";
    const wanted = raw === "" ? [] : raw.split(",").map((s) => s.trim());
    const unknown = wanted.find((s) => !(STATUS_NAMES as readonly string[]).includes(s));
    if (unknown !== undefined) {
      return validation([
        {
          field: "status",
          reason: `unknown status ${JSON.stringify(unknown)}: use up, degraded, down or unknown`,
        },
      ]);
    }
    const labelled = [...this.channels.values()].filter((c) =>
      Object.entries(selected.terms).every(([k, v]) => c.labels[k] === v),
    );
    const counts = { up: 0, degraded: 0, down: 0, unknown: 0 };
    for (const channel of labelled) counts[this.judgeChannel(channel.id).status] += 1;
    const matching = labelled.filter(
      (c) => wanted.length === 0 || wanted.includes(this.judgeChannel(c.id).status),
    );
    const limit = Math.min(Number(query.get("limit") ?? this.pageSize), this.pageSize);
    const start = Number(query.get("cursor") ?? 0);
    const stripEnd = Math.floor(this.now / 60_000) * 60_000 + 60_000;
    const rawFrom = stripEnd - PROVISIONAL_MINUTES * 60_000;
    // The rollup finishes whole minutes, so what it has reached ends on a minute.
    const rolledUpTo =
      this.rollupLagMs === null
        ? null
        : Math.floor((this.now - this.rollupLagMs) / 60_000) * 60_000;
    const provisionalFrom = rolledUpTo === null ? rawFrom : Math.max(rolledUpTo, rawFrom);
    return {
      status: 200,
      body: {
        as_of: this.stamp(),
        counts,
        strip_start: this.stamp(stripEnd - STRIP_MINUTES * 60_000),
        strip_provisional_from: this.stamp(provisionalFrom),
        rollup_lag_ms: this.rollupLagMs,
        items: matching.slice(start, start + limit).map((c) => this.channelOverview(c)),
        next_cursor: start + limit < matching.length ? String(start + limit) : null,
      },
    };
  }

  /** Every endpoint is probed by the one fake agent. */
  static readonly AGENT_ID = "agent-eu-west-1-a";

  private currentStatus(endpoint: Endpoint) {
    const h = this.healthOf(endpoint.id);
    return {
      id: endpoint.id,
      channel_id: endpoint.channel_id,
      name: endpoint.name,
      enabled: endpoint.enabled,
      status: h.status,
      reason: h.reason,
      since: h.since,
      version: h.version,
      checks: h.checks,
      assignment: endpoint.enabled
        ? { agent_id: FakeApi.AGENT_ID, generation: 3, since: h.since, unassigned_reason: null }
        : { agent_id: null, generation: null, since: null, unassigned_reason: "endpoint disabled" },
      last_observation_at: h.since === null ? null : this.stamp(),
      stale_after: h.since === null ? null : this.stamp(this.now + 30_000),
      live_edge_lag_ms: h.lagMs,
      speed_ratio: h.speedRatio,
    };
  }

  private channelStatus(id: string): FakeResponse {
    const channel = this.channels.get(id);
    if (channel === undefined) return problem(404, "not_found", "channel not found");
    const overview = this.channelOverview(channel);
    return {
      status: 200,
      body: {
        id: channel.id,
        name: channel.name,
        labels: channel.labels,
        status: overview.status,
        since: overview.since,
        version: overview.version,
        reason: overview.reason,
        endpoints: this.channelEndpoints(id).map((e) => this.currentStatus(e)),
      },
    };
  }

  /** Newest first, paged by index like every other list of the fake. */
  private newestFirst<T>(items: readonly T[], query: URLSearchParams): FakeResponse {
    return this.page([...items].reverse(), query);
  }

  private endpointHistory(id: string, what: string, query: URLSearchParams): FakeResponse {
    const endpoint = this.endpoints.get(id);
    if (endpoint === undefined) return problem(404, "not_found", "endpoint not found");
    const polls = this.polls.get(id) ?? [];
    switch (what) {
      case "status":
        return {
          status: 200,
          body: {
            ...this.currentStatus(endpoint),
            newest_poll: polls.at(-1) ?? null,
            newest_ladder:
              polls.findLast((p) => p.ladder !== null && p.ladder !== undefined) ?? null,
          },
        };
      case "status-changes":
        return this.newestFirst(
          this.changes.filter((c) => c.endpoint_id === id),
          query,
        );
      case "polls":
        return this.newestFirst(polls, query);
      case "samples":
        return this.newestFirst(this.samples.get(id) ?? [], query);
      default:
        return this.timeline(id, query);
    }
  }

  /** Cells a test set, or, at minute resolution, the endpoint's strip as minute cells. */
  private timeline(id: string, query: URLSearchParams): FakeResponse {
    const resolution = (query.get("resolution") ?? "minute") as TimelineResolution;
    if (!["poll", "minute", "hour"].includes(resolution)) {
      return validation([{ field: "resolution", reason: "must be poll, minute or hour" }]);
    }
    const span = { poll: 30 * 60_000, minute: 24 * 3_600_000, hour: 7 * 86_400_000 }[resolution];
    const to = this.now;
    const from = to - span;
    const set = this.timelines.get(id)?.[resolution];
    const health = this.healthOf(id);
    const stripStart = Math.floor(to / 60_000) * 60_000 + 60_000 - STRIP_MINUTES * 60_000;
    const cells =
      set ??
      (resolution === "minute"
        ? health.strip.flatMap((status, index) =>
            status === null
              ? []
              : [
                  {
                    start: this.stamp(stripStart + index * 60_000),
                    status,
                    reason: status === health.status ? health.reason : null,
                    polls_up: status === "up" ? 12 : 0,
                    polls_degraded: status === "degraded" ? 12 : 0,
                    polls_down: status === "down" ? 12 : 0,
                    polls_unknown: status === "unknown" ? 12 : 0,
                    failed_reads: status === "down" ? 12 : 0,
                    samples: 2,
                    failed_samples: 0,
                    bytes: 1_200_000,
                    max_lag_ms: health.lagMs,
                    max_speed_ratio: health.speedRatio,
                    provisional: index >= STRIP_MINUTES - PROVISIONAL_MINUTES,
                  },
                ],
          )
        : []);
    return {
      status: 200,
      body: { resolution, from: this.stamp(from), to: this.stamp(to), cells, truncated: false },
    };
  }

  /** An agent registers: live, seen `secondsAgo` before now. */
  addAgent(
    name: string,
    region: string,
    options: {
      live?: boolean;
      secondsAgo?: number;
      assigned?: number;
      clockOffsetMs?: number | null;
    } = {},
  ): Agent {
    const agent: Agent = {
      id: `agent-${region}-${String(this.agents.length + 1).padStart(2, "0")}`,
      name,
      region,
      version: "0.1.0+1c62f5e",
      protocol_version: 1,
      capabilities: { source_kinds: ["static"], credential_kinds: ["static"], formats: ["hls"] },
      registered_at: this.stamp(this.now - 86_400_000),
      last_seen_at: this.stamp(this.now - (options.secondsAgo ?? 2) * 1_000),
      live: options.live ?? true,
      assigned_endpoints: options.assigned ?? 0,
      clock_offset_ms: options.clockOffsetMs === undefined ? 12 : options.clockOffsetMs,
    };
    this.agents.push(agent);
    return agent;
  }

  private listAgents(query: URLSearchParams): FakeResponse {
    if (!this.me.permissions.includes("agents:read")) {
      return {
        status: 403,
        body: {
          type: "about:blank",
          title: "Forbidden",
          status: 403,
          code: "forbidden",
          detail: "this needs the agents:read permission",
        },
      };
    }
    const live = query.get("live");
    const items = this.agents.filter((a) => live === null || String(a.live) === live);
    const page = this.page(items, query);
    return { ...page, body: { as_of: this.stamp(), ...(page.body as object) } };
  }

  private startProbeTest(body: Record<string, unknown>): FakeResponse {
    const errors = this.endpointProblems({ source: {}, ...body });
    if (errors.length > 0) return validation(errors);
    const url = String(asRecord(body["source"])["url"] ?? "").trim();
    if (!this.hostAllowed(url, body["auth_profile_id"])) {
      return validation([{ field: "source.url", reason: HOST_NOT_ALLOWED }]);
    }
    const open = [...this.probeTests.values()].filter(
      (t) => t.status === "pending" || t.status === "running",
    ).length;
    if (open >= this.openProbeTestLimit) {
      return {
        status: 429,
        body: {
          type: "about:blank",
          title: "Too Many Requests",
          status: 429,
          code: "too_many_probe_tests",
          detail: `the tenant already has ${open} probe tests waiting or running; retry when one finishes`,
        },
      };
    }
    const at = this.tick();
    const test: ProbeTest = {
      id: this.id("0000000f"),
      status: "pending",
      format: "hls",
      source: { kind: "static", url },
      auth_profile_id: typeof body["auth_profile_id"] === "string" ? body["auth_profile_id"] : null,
      created_at: at,
      expires_at: this.stamp(this.now + 30_000),
    };
    this.probeTests.set(test.id, test);
    return { status: 202, body: test };
  }

  private readProbeTest(id: string): FakeResponse {
    const test = this.probeTests.get(id);
    if (test === undefined) return problem(404, "not_found", "probe test not found");
    let next: ProbeTest = test;
    if (test.status === "pending") {
      next = { ...test, status: "running", agent_id: FakeApi.AGENT_ID, claimed_at: this.tick() };
    } else if (test.status === "running") {
      const outcome = this.probeTestOutcome(test.source.url);
      next =
        outcome === "expire"
          ? { ...test, status: "expired" }
          : { ...test, status: "completed", completed_at: this.tick(), result: outcome };
    }
    this.probeTests.set(id, next);
    return { status: 200, body: next };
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
    this.health.delete(id);
    // The channel's status follows its remaining endpoints (a `channel` event on the server).
    this.judgeChannel(current.channel_id);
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

/**
 * What an agent finds at a URL: a live ladder of three renditions, or, for a path with
 * "missing" in it, a 404 at the first request.
 */
export function exampleProbeTestResult(url: string): ProbeTestResult {
  const started = "2027-01-15T08:00:02Z";
  if (url.includes("missing")) {
    return {
      started_at: started,
      requests: [exampleRequest("missing/master.m3u8", 404, 61.3)],
      failure: { kind: "http_status", status: 404, detail: "the origin answered 404 Not Found" },
      findings: null,
    };
  }
  return {
    started_at: started,
    requests: [
      exampleRequest("master.m3u8", 200, 92.4),
      exampleRequest("1080p/index.m3u8", 200, 71.8),
      exampleRequest("720p/index.m3u8", 200, 66.1),
      exampleRequest("360p/index.m3u8", 200, 64.9),
    ],
    failure: null,
    findings: {
      manifest: "ladder",
      live: true,
      target_duration_ms: 4_000,
      program_date_time: true,
      encryption: "none",
      renditions: [
        {
          key: "1080p/index.m3u8",
          bandwidth: 6_000_000,
          resolution: "1920x1080",
          codecs: "avc1.640028,mp4a.40.2",
        },
        {
          key: "720p/index.m3u8",
          bandwidth: 3_000_000,
          resolution: "1280x720",
          codecs: "avc1.4d401f,mp4a.40.2",
        },
        {
          key: "360p/index.m3u8",
          bandwidth: 800_000,
          resolution: "640x360",
          codecs: "avc1.42c01e,mp4a.40.2",
        },
      ],
      diagnostics: [
        { line: 7, message: "EXT-X-PROGRAM-DATE-TIME jumps back 0.2 s between segments" },
      ],
      notes: [],
    },
  };
}

/** A documentation address (TEST-NET-3), never a real edge. */
export const EXAMPLE_EDGE = "203.0.113.24";

/**
 * A request as the server records it: secret query values already `REDACTED`, request headers
 * never kept, only the response headers the request log shows.
 */
export function exampleRequest(
  path: string,
  status: number | null,
  elapsedMs = 84.2,
): RequestRecord {
  return {
    url: `https://cdn.example.net/live/${path}?token=REDACTED`,
    elapsed_ms: elapsedMs,
    bytes: status === 200 ? 2_310 : 0,
    status,
    time_to_first_byte_ms: elapsedMs / 2,
    server_ip: EXAMPLE_EDGE,
    headers: [
      { name: "x-cache", value: "Hit from cloudfront" },
      { name: "age", value: "1" },
    ],
    redirects: [],
  };
}

/** A reload round of two renditions; `failed` makes the first one a 404. */
export function examplePoll(observedAt: string, status: Status, failed = false): Poll {
  const read = (rendition: string, broken: boolean) => ({
    rendition,
    started_at: observedAt,
    elapsed_ms: 84.2,
    request: exampleRequest(rendition, broken ? 404 : 200),
    failure: broken
      ? { kind: "http_status" as const, status: 404, detail: "the origin answered 404 Not Found" }
      : null,
    playlist: broken
      ? null
      : {
          target_duration_ms: 4_000,
          newest_sequence: 18_452,
          segment_count: 6,
          newest_segment_duration_ms: 4_000,
          mean_segment_duration_ms: 4_000,
          newest_segment_start: observedAt,
          cadence_spread_ms: 0,
          ended: false,
          gaps: null,
          timeline_breaks: [],
          timeline_breaks_known_from: 18_447,
          spec_warnings: [],
        },
  });
  return {
    observed_at: observedAt,
    agent_id: FakeApi.AGENT_ID,
    generation: 3,
    status,
    failed_reads: failed ? 1 : 0,
    bytes: failed ? 2_310 : 4_620,
    max_lag_ms: 8_200,
    ladder: null,
    renditions: [read("720p/index.m3u8", failed), read("360p/index.m3u8", false)],
  };
}

/** A timed segment download. */
export function exampleSample(observedAt: string, sequence: number, speedRatio = 0.31): Sample {
  return {
    observed_at: observedAt,
    agent_id: FakeApi.AGENT_ID,
    generation: 3,
    rendition: "360p/index.m3u8",
    sequence,
    segment_duration_ms: 4_000,
    bytes: 412_000,
    speed_ratio: speedRatio,
    time_to_first_byte_ms: 38.5,
    total_ms: 4_000 * speedRatio,
    failure: null,
    request: exampleRequest(`360p/segment_${sequence}.ts`, 200, 4_000 * speedRatio),
  };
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
