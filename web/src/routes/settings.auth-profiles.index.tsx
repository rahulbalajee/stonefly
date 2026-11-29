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
import { Card, CardFooter } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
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
            <Table>
              <TableCaption>Auth profiles</TableCaption>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Allowed hosts</TableHead>
                  <TableHead>Sends</TableHead>
                  <TableHead>Last changed</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {profiles.map((profile) => (
                  <TableRow key={profile.id}>
                    <TableCell>
                      <Link
                        to="/settings/auth-profiles/$id"
                        params={{ id: profile.id }}
                        className="font-semibold text-accent underline-offset-4 hover:underline"
                      >
                        {profile.name}
                      </Link>
                    </TableCell>
                    <TableCell className="font-mono text-xs leading-6 break-all">
                      {profile.allowed_hosts.join(", ")}
                    </TableCell>
                    <TableCell>{credentialSummaryText(profile.credential)}</TableCell>
                    <TableCell className="whitespace-nowrap text-muted tabular-nums">
                      <time dateTime={profile.updated_at}>
                        {formatDateTime(profile.updated_at)}
                      </time>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
            {list.hasNextPage && (
              <CardFooter>
                <Button
                  size="sm"
                  disabled={list.isFetchingNextPage}
                  onClick={() => void list.fetchNextPage()}
                >
                  {list.isFetchingNextPage ? "Loading" : "Show more"}
                </Button>
              </CardFooter>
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
