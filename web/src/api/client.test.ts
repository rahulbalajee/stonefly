import { describe, expect, it } from "vitest";
import { ApiError, createApiClient, unwrap } from "./client";

function clientReturning(response: Response) {
  return createApiClient({ baseUrl: "http://stonefly.test", fetch: async () => response });
}

describe("unwrap", () => {
  it("returns the body of a successful call", async () => {
    const api = clientReturning(
      new Response(JSON.stringify({ email: "a@b.c" }), {
        headers: { "content-type": "application/json" },
      }),
    );
    const me = unwrap(await api.GET("/api/v1/me"));
    expect(me.email).toBe("a@b.c");
  });

  it("turns a problem document into an ApiError with its code, detail and request id", async () => {
    const api = clientReturning(
      new Response(
        JSON.stringify({
          type: "about:blank",
          title: "Service Unavailable",
          status: 503,
          code: "unavailable",
          detail: "a dependency is unavailable",
        }),
        {
          status: 503,
          headers: { "content-type": "application/problem+json", "x-request-id": "req-1" },
        },
      ),
    );
    const result = await api.GET("/api/v1/me");

    const error = (() => {
      try {
        unwrap(result);
      } catch (caught) {
        return caught;
      }
      return undefined;
    })();

    expect(error).toBeInstanceOf(ApiError);
    const apiError = error as ApiError;
    expect(apiError.status).toBe(503);
    expect(apiError.code).toBe("unavailable");
    expect(apiError.detail).toBe("a dependency is unavailable");
    expect(apiError.requestId).toBe("req-1");
    expect(apiError.isTransient).toBe(true);
  });

  it("handles an error body that is not a problem document", async () => {
    const api = clientReturning(new Response("bad gateway", { status: 502 }));
    const result = await api.GET("/api/v1/me");
    try {
      unwrap(result);
      expect.unreachable();
    } catch (caught) {
      const apiError = caught as ApiError;
      expect(apiError.code).toBe("unexpected_response");
      expect(apiError.message).toBe("Request failed with status 502");
    }
  });

  it("does not treat a client error as transient", async () => {
    const api = clientReturning(
      new Response(
        JSON.stringify({ type: "about:blank", title: "x", status: 401, code: "unauthenticated" }),
        { status: 401, headers: { "content-type": "application/problem+json" } },
      ),
    );
    try {
      unwrap(await api.GET("/api/v1/me"));
      expect.unreachable();
    } catch (caught) {
      expect((caught as ApiError).isTransient).toBe(false);
    }
  });
});
