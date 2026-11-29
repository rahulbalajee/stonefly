import type { QueryClient } from "@tanstack/react-query";
import {
  createRootRouteWithContext,
  type ErrorComponentProps,
  Link,
  Outlet,
} from "@tanstack/react-router";
import type { ApiClient } from "@/api/client";
import { AppShell } from "@/components/app-shell";
import { ErrorPanel } from "@/components/error-panel";

export interface RouterContext {
  queryClient: QueryClient;
  api: ApiClient;
}

export const Route = createRootRouteWithContext<RouterContext>()({
  component: RootLayout,
  notFoundComponent: NotFound,
  errorComponent: RouteError,
});

function RootLayout() {
  return (
    <AppShell>
      <Outlet />
    </AppShell>
  );
}

function NotFound() {
  return (
    <div className="flex flex-col items-start gap-2">
      <h1 className="text-title font-bold tracking-tight">Page not found</h1>
      <p className="text-muted">There is nothing at this address.</p>
      <Link to="/" className="font-medium text-accent underline underline-offset-4">
        Go to the overview
      </Link>
    </div>
  );
}

function RouteError({ error, reset }: ErrorComponentProps) {
  return (
    <AppShell>
      <ErrorPanel title="This page failed to load" error={error} onRetry={reset} />
    </AppShell>
  );
}
