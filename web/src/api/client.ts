import createClient, { type Client } from "openapi-fetch";
import type { components, paths } from "./schema.gen";

type Schemas = components["schemas"];

export type Problem = Schemas["Problem"];
export type FieldError = Schemas["FieldError"];
export type Me = Schemas["Me"];
export type Permission = Schemas["Permission"];
export type Role = Schemas["Role"];

export type Channel = Schemas["Channel"];
export type ChannelPage = Schemas["ChannelPage"];
export type CreateChannel = Schemas["CreateChannel"];
export type UpdateChannel = Schemas["UpdateChannel"];
export type Endpoint = Schemas["Endpoint"];
export type EndpointPage = Schemas["EndpointPage"];
export type NewEndpoint = Schemas["NewEndpoint"];
export type CreateEndpoint = Schemas["CreateEndpoint"];
export type UpdateEndpoint = Schemas["UpdateEndpoint"];
export type EndpointSource = Schemas["EndpointSource"];
export type AuthProfile = Schemas["AuthProfile"];
export type AuthProfilePage = Schemas["AuthProfilePage"];
export type CreateAuthProfile = Schemas["CreateAuthProfile"];
export type UpdateAuthProfile = Schemas["UpdateAuthProfile"];
export type CredentialInput = Schemas["CredentialInput"];
export type CredentialSummary = Schemas["CredentialSummary"];
export type ProbeProfile = Schemas["ProbeProfile"];

export type Status = Schemas["Status"];
export type StatusCounts = Schemas["StatusCountsDto"];
export type StatusOverview = Schemas["StatusOverview"];
export type ChannelOverview = Schemas["ChannelOverview"];
export type EndpointOverview = Schemas["EndpointOverview"];
export type ChannelStatus = Schemas["ChannelStatus"];
export type EndpointCurrentStatus = Schemas["EndpointCurrentStatus"];
export type EndpointStatus = Schemas["EndpointStatus"];
export type Check = Schemas["Check"];
export type CheckLevel = Schemas["CheckLevel"];
export type StatusChange = Schemas["StatusChange"];
export type StatusChangePage = Schemas["StatusChangePage"];
export type Timeline = Schemas["Timeline"];
export type TimelineCell = Schemas["TimelineCell"];
export type TimelineResolution = Schemas["TimelineResolution"];
export type Poll = Schemas["Poll"];
export type PollPage = Schemas["PollPage"];
export type Sample = Schemas["Sample"];
export type SamplePage = Schemas["SamplePage"];
export type RenditionRead = Schemas["RenditionRead"];
export type RequestRecord = Schemas["RequestRecord"];
export type FetchFailure = Schemas["FetchFailure"];
export type SpecWarning = Schemas["SpecWarning"];
export type Agent = Schemas["Agent"];
export type AgentPage = Schemas["AgentPage"];
export type NewProbeTest = Schemas["NewProbeTest"];
export type ProbeTest = Schemas["ProbeTest"];
export type ProbeTestResult = Schemas["ProbeTestResult"];
export type ProbeTestFindings = Schemas["ProbeTestFindings"];

/** The events of `GET /api/v1/events`, by their SSE event name. */
export type StatusChangeEvent = Schemas["StatusChangeEvent"];
export type ChannelChangeEvent = Schemas["ChannelChangeEvent"];
export type StreamReadyEvent = Schemas["StreamReadyEvent"];
export type StreamHeartbeatEvent = Schemas["StreamHeartbeatEvent"];
export type StreamResyncEvent = Schemas["StreamResyncEvent"];
export type StreamClosedEvent = Schemas["StreamClosedEvent"];
export type StreamClosedReason = Schemas["StreamClosedReason"];

export type ApiClient = Client<paths>;

export interface ApiClientOptions {
  /** Origin of the API. Empty means same origin, which is how every environment serves it. */
  baseUrl?: string;
  /** Replaces the global fetch, for tests. */
  fetch?: (request: Request) => Promise<Response>;
}

export function createApiClient(options: ApiClientOptions = {}): ApiClient {
  const fetchImpl = options.fetch ?? ((request: Request) => globalThis.fetch(request));
  return createClient<paths>({
    baseUrl: options.baseUrl ?? "",
    fetch: fetchImpl,
    headers: { Accept: "application/json, application/problem+json" },
    credentials: "same-origin",
  });
}

/** A failed API call, carrying the problem document the server returned when there was one. */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly detail: string | undefined;
  readonly requestId: string | undefined;
  /** Each rejected input of a `validation_failed` problem; empty for every other problem. */
  readonly fieldErrors: readonly FieldError[];

  constructor(response: Response, body: unknown) {
    const problem = isProblem(body) ? body : undefined;
    const detail = problem?.detail ?? undefined;
    super(detail ?? problem?.title ?? `Request failed with status ${response.status}`);
    this.name = "ApiError";
    this.status = response.status;
    this.code = problem?.code ?? "unexpected_response";
    this.detail = detail;
    this.requestId = response.headers.get("x-request-id") ?? undefined;
    this.fieldErrors = Array.isArray(problem?.errors) ? problem.errors.filter(isFieldError) : [];
  }

  /** Worth retrying: the server or a dependency was unavailable, not the request itself. */
  get isTransient(): boolean {
    return this.status >= 500 || this.status === 429;
  }

  /** Someone saved the resource after it was read: reload it before trying again. */
  get isVersionConflict(): boolean {
    return this.status === 409 && this.code === "version_conflict";
  }
}

function isProblem(body: unknown): body is Problem {
  return (
    typeof body === "object" &&
    body !== null &&
    typeof (body as Record<string, unknown>)["code"] === "string" &&
    typeof (body as Record<string, unknown>)["status"] === "number"
  );
}

function isFieldError(entry: unknown): entry is FieldError {
  return (
    typeof entry === "object" &&
    entry !== null &&
    typeof (entry as Record<string, unknown>)["field"] === "string" &&
    typeof (entry as Record<string, unknown>)["reason"] === "string"
  );
}

type FetchResult<T> =
  | { data: T; error?: never; response: Response }
  | { data?: never; error: unknown; response: Response };

/** Returns the body of a successful call and throws an `ApiError` for anything else. */
export function unwrap<T>(result: FetchResult<T>): T {
  if (result.error !== undefined || !result.response.ok) {
    throw new ApiError(result.response, result.error);
  }
  return result.data as T;
}
