import { createFileRoute } from "@tanstack/react-router";
import { Radio } from "lucide-react";
import type { Permission } from "@/api/client";
import { useMe } from "@/api/queries";
import { ErrorPanel } from "@/components/error-panel";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";

export const Route = createFileRoute("/")({
  component: Overview,
});

const PERMISSION_LABELS: Record<Permission, string> = {
  view_monitoring: "View monitoring",
  manage_monitoring: "Manage streams",
  manage_alerting: "Manage alerting",
  administer: "Administer",
  "channels:read": "View channels",
  "channels:write": "Manage channels",
  "auth_profiles:read": "View auth profiles",
  "auth_profiles:write": "Manage auth profiles",
};

function Overview() {
  return (
    <div className="flex flex-col gap-6">
      <div>
        <h1 className="text-2xl font-semibold tracking-tight">Overview</h1>
        <p className="text-muted">Live stream health at a glance.</p>
      </div>
      <SignedInCard />
      <Card>
        <CardContent className="flex flex-col items-center gap-3 py-12 text-center">
          <Radio className="size-8 text-muted" aria-hidden="true" />
          <p className="font-medium">No streams are monitored yet</p>
          <p className="max-w-md text-sm text-muted">
            Streams you add appear here with their live status.
          </p>
        </CardContent>
      </Card>
    </div>
  );
}

function SignedInCard() {
  const me = useMe();
  if (me.isPending) {
    return <Skeleton className="h-28 w-full" />;
  }
  if (me.isError) {
    return (
      <ErrorPanel
        title="Could not load your account"
        error={me.error}
        onRetry={() => void me.refetch()}
      />
    );
  }
  return (
    <Card>
      <CardHeader>
        <CardTitle>Signed in as {me.data.display_name}</CardTitle>
        <CardDescription>{me.data.email}</CardDescription>
      </CardHeader>
      <CardContent>
        <ul aria-label="Your permissions" className="flex flex-wrap gap-2">
          {me.data.permissions.map((permission) => (
            <li
              key={permission}
              className="rounded-full border border-line px-2.5 py-0.5 text-xs text-muted"
            >
              {PERMISSION_LABELS[permission]}
            </li>
          ))}
        </ul>
      </CardContent>
    </Card>
  );
}
