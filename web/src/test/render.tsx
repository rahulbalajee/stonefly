import { createMemoryHistory } from "@tanstack/react-router";
import { render } from "@testing-library/react";
import { createApiClient } from "@/api/client";
import { LiveEvents } from "@/api/events";
import { createQueryClient } from "@/api/queries";
import { App } from "@/app";
import { createAppRouter } from "@/router";
import { fakeSources } from "./fake-event-source";

type Handler = (request: Request) => Response | Promise<Response>;

export function json(body: unknown, status = 200, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...headers },
  });
}

export function problem(status: number, code: string, detail: string, requestId?: string) {
  return new Response(
    JSON.stringify({ type: "about:blank", title: "Error", status, code, detail }),
    {
      status,
      headers: {
        "content-type": "application/problem+json",
        ...(requestId === undefined ? {} : { "x-request-id": requestId }),
      },
    },
  );
}

/** Renders the whole app at `path`, with `handler` answering every API request. */
export function renderApp(handler: Handler, path = "/") {
  const requests: Request[] = [];
  const api = createApiClient({
    baseUrl: "http://stonefly.test",
    fetch: async (request) => {
      requests.push(request);
      return handler(request);
    },
  });
  const queryClient = createQueryClient();
  queryClient.setDefaultOptions({
    ...queryClient.getDefaultOptions(),
    queries: { ...queryClient.getDefaultOptions().queries, retryDelay: 0 },
  });
  const router = createAppRouter(
    { api, queryClient },
    createMemoryHistory({ initialEntries: [path] }),
  );
  // The test plays the event stream's server through `events`.
  const events = fakeSources();
  const live = new LiveEvents({ queryClient, createSource: events.create });
  const result = render(<App api={api} queryClient={queryClient} router={router} live={live} />);
  return { ...result, requests, router, events, live, queryClient };
}
