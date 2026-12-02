import { CSPProvider } from "@base-ui/react/csp-provider";
import { type QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import type { ApiClient } from "./api/client";
import { ApiClientProvider } from "./api/context";
import { type LiveEvents, LiveEventsProvider } from "./api/events";
import { PreferencesProvider } from "./lib/preferences-context";
import type { createAppRouter } from "./router";

interface AppProps {
  api: ApiClient;
  queryClient: QueryClient;
  router: ReturnType<typeof createAppRouter>;
  /** The tab's one live event stream. */
  live: LiveEvents;
}

/**
 * Every provider the app needs. Tests render this with fakes instead of the real API.
 *
 * The Content Security Policy refuses inline `<style>` elements (style-src 'self'), so Base UI
 * is told not to write any; the one rule it would write is in styles.css.
 */
export function App({ api, queryClient, router, live }: AppProps) {
  return (
    <CSPProvider disableStyleElements>
      <PreferencesProvider>
        <ApiClientProvider client={api}>
          <QueryClientProvider client={queryClient}>
            <LiveEventsProvider live={live}>
              <RouterProvider router={router} />
            </LiveEventsProvider>
          </QueryClientProvider>
        </ApiClientProvider>
      </PreferencesProvider>
    </CSPProvider>
  );
}
