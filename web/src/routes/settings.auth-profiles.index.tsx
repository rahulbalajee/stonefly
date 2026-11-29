import { useInfiniteQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { KeyRound, Plus } from "lucide-react";
import { useApiClient } from "@/api/context";
import { authProfileListQuery, useCan } from "@/api/monitoring";
import { credentialSummaryText } from "@/components/auth-profile-form";
import { ErrorPanel } from "@/components/error-panel";
import { PageHeader } from "@/components/page-header";
import { ReadFailed } from "@/components/read-failed";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { formatDateTime } from "@/lib/format";

export const Route = createFileRoute("/settings/auth-profiles/")({
  component: AuthProfiles,
});

function AuthProfiles() {
  const api = useApiClient();
  const canWrite = useCan("auth_profiles:write");
  const list = useInfiniteQuery(authProfileListQuery(api));
  const profiles = list.data?.pages.flatMap((page) => page.items) ?? [];

  return (
    <div className="flex flex-col gap-4">
      <PageHeader
        level="h2"
        title="Auth profiles"
        description="Credentials for streams that need a header, query parameter, cookie or token. Secret values are never shown."
        actions={
          canWrite ? (
            <Link
              to="/settings/auth-profiles/new"
              className={buttonVariants({ variant: "primary" })}
            >
              <Plus aria-hidden="true" />
              Add auth profile
            </Link>
          ) : undefined
        }
      />
      {/* A failed read in the background keeps the list; say it is the last read's. */}
      {list.isRefetchError && (
        <ReadFailed
          subject="The auth profiles"
          shown="The list is"
          error={list.error}
          readAt={list.dataUpdatedAt}
        />
      )}
      <Card>
        {list.isPending ? (
          <div className="flex flex-col gap-2 p-5">
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
          </div>
        ) : list.isError && list.data === undefined ? (
          <div className="p-5">
            <ErrorPanel
              title="Could not load the auth profiles"
              error={list.error}
              onRetry={() => void list.refetch()}
            />
          </div>
        ) : profiles.length === 0 ? (
          <div className="flex flex-col items-center gap-3 px-5 py-12 text-center">
            <KeyRound className="size-8 text-muted" aria-hidden="true" />
            <p className="font-medium">No auth profiles yet</p>
            <p className="max-w-md text-sm text-muted">
              Most streams need none. Add one when a CDN or origin asks for a token.
            </p>
          </div>
        ) : (
          <>
            <div className="overflow-x-auto">
              <table className="w-full border-collapse text-left text-sm">
                <caption className="sr-only">Auth profiles</caption>
                <thead>
                  <tr className="border-b border-line text-xs text-muted">
                    <th scope="col" className="px-5 py-2.5 font-medium">
                      Name
                    </th>
                    <th scope="col" className="px-5 py-2.5 font-medium">
                      Allowed hosts
                    </th>
                    <th scope="col" className="px-5 py-2.5 font-medium">
                      Sends
                    </th>
                    <th scope="col" className="px-5 py-2.5 font-medium">
                      Last changed
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {profiles.map((profile) => (
                    <tr key={profile.id} className="border-b border-line last:border-b-0">
                      <td className="px-5 py-3 align-top">
                        <Link
                          to="/settings/auth-profiles/$id"
                          params={{ id: profile.id }}
                          className="font-medium text-accent underline-offset-4 hover:underline"
                        >
                          {profile.name}
                        </Link>
                      </td>
                      <td className="px-5 py-3 align-top font-mono text-xs break-all">
                        {profile.allowed_hosts.join(", ")}
                      </td>
                      <td className="px-5 py-3 align-top">
                        {credentialSummaryText(profile.credential)}
                      </td>
                      <td className="px-5 py-3 align-top whitespace-nowrap text-muted">
                        <time dateTime={profile.updated_at}>
                          {formatDateTime(profile.updated_at)}
                        </time>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            {list.hasNextPage && (
              <div className="border-t border-line px-5 py-3">
                <Button
                  size="sm"
                  disabled={list.isFetchingNextPage}
                  onClick={() => void list.fetchNextPage()}
                >
                  {list.isFetchingNextPage ? "Loading" : "Show more"}
                </Button>
              </div>
            )}
            {list.isFetchNextPageError && (
              <div className="px-5 pb-5">
                <ErrorPanel
                  title="Could not load more auth profiles"
                  error={list.error}
                  onRetry={() => void list.fetchNextPage()}
                />
              </div>
            )}
          </>
        )}
      </Card>
    </div>
  );
}
