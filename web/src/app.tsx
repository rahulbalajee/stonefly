import { type QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import type { ApiClient } from "./api/client";
import { ApiClientProvider } from "./api/context";
import { PreferencesProvider } from "./lib/preferences-context";
import type { createAppRouter } from "./router";

interface AppProps {
  api: ApiClient;
  queryClient: QueryClient;
  router: ReturnType<typeof createAppRouter>;
}

/** Every provider the app needs. Tests render this with fakes instead of the real API. */
export function App({ api, queryClient, router }: AppProps) {
  return (
    <PreferencesProvider>
      <ApiClientProvider client={api}>
        <QueryClientProvider client={queryClient}>
          <RouterProvider router={router} />
        </QueryClientProvider>
      </ApiClientProvider>
    </PreferencesProvider>
  );
}
