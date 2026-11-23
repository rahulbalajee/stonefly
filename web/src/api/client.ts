import createClient, { type Client } from "openapi-fetch";
import type { components, paths } from "./schema.gen";

export type Problem = components["schemas"]["Problem"];
export type Me = components["schemas"]["Me"];
export type Permission = components["schemas"]["Permission"];
export type Role = components["schemas"]["Role"];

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

  constructor(response: Response, body: unknown) {
    const problem = isProblem(body) ? body : undefined;
    const detail = problem?.detail ?? undefined;
    super(detail ?? problem?.title ?? `Request failed with status ${response.status}`);
    this.name = "ApiError";
    this.status = response.status;
    this.code = problem?.code ?? "unexpected_response";
    this.detail = detail;
    this.requestId = response.headers.get("x-request-id") ?? undefined;
  }

  /** Worth retrying: the server or a dependency was unavailable, not the request itself. */
  get isTransient(): boolean {
    return this.status >= 500 || this.status === 429;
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
