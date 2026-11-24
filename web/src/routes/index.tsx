import { useInfiniteQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { Plus, Radio } from "lucide-react";
import { useEffect, useState } from "react";
import { ApiError } from "@/api/client";
import { useApiClient } from "@/api/context";
import { channelListQuery, useCan } from "@/api/monitoring";
import { ErrorPanel } from "@/components/error-panel";
import { PageHeader } from "@/components/page-header";
import { StreamTable } from "@/components/stream-table";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Field } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";

interface OverviewSearch {
  /** A label selector, `key=value` terms separated by commas, passed to the API as is. */
  labels?: string;
}

export const Route = createFileRoute("/")({
  // The filter lives in the address, so a filtered view can be bookmarked and shared.
  validateSearch: (search: Record<string, unknown>): OverviewSearch => {
    const labels = search["labels"];
    return typeof labels === "string" && labels.trim() !== "" ? { labels: labels.trim() } : {};
  },
  component: Overview,
});

/**
 * The stream list. PR 1.6b adds the status counts, the status filter and the live columns to
 * this page; the label filter, paging and table here are what they build on.
 */
function Overview() {
  const canWrite = useCan("channels:write");
  return (
    <div className="flex flex-col gap-6">
      <PageHeader
        title="Overview"
        description="Live stream health at a glance."
        actions={
          canWrite ? (
            <Link to="/streams/new" className={buttonVariants({ variant: "primary" })}>
              <Plus aria-hidden="true" />
              Add stream
            </Link>
          ) : undefined
        }
      />
      <StreamList />
    </div>
  );
}

function StreamList() {
  const { labels = "" } = Route.useSearch();
  const navigate = Route.useNavigate();
  const api = useApiClient();
  const list = useInfiniteQuery(channelListQuery(api, labels));
  const [filter, setFilter] = useState(labels);

  // Follow the address when it changes under the form (back and forward buttons).
  useEffect(() => setFilter(labels), [labels]);

  const applyFilter = (value: string) =>
    void navigate({ search: value.trim() === "" ? {} : { labels: value.trim() } });

  // A selector the API refuses is the operator's typing, not an outage: say so at the field.
  const selectorErrors =
    list.error instanceof ApiError && list.error.status === 422
      ? list.error.fieldErrors.map((e) => e.reason)
      : [];
  const channels = list.data?.pages.flatMap((page) => page.items) ?? [];

  return (
    <Card aria-labelledby="streams-heading">
      <div className="flex flex-col gap-4 border-b border-line px-5 py-4">
        <h2 id="streams-heading" className="text-base font-semibold">
          Streams
        </h2>
        <search>
          <form
            aria-label="Filter streams"
            className="flex flex-wrap items-start gap-2"
            onSubmit={(event) => {
              event.preventDefault();
              applyFilter(filter);
            }}
          >
            <Field
              path="labels-filter"
              label="Filter by labels"
              description="key=value terms separated by commas; every term must match."
              errors={selectorErrors}
              className="min-w-0 flex-1 basis-64"
            >
              {(control) => (
                <Input
                  {...control}
                  value={filter}
                  placeholder="customer=Example Sports,tier=premium"
                  autoComplete="off"
                  spellCheck={false}
                  onChange={(event) => setFilter(event.target.value)}
                />
              )}
            </Field>
            {/* Aligns the buttons with the input, below its label, at any text size. */}
            <div className="flex gap-2 sm:mt-[calc(1.25rem+0.375rem)]">
              <Button type="submit">Filter</Button>
              {labels !== "" && (
                <Button
                  variant="ghost"
                  onClick={() => {
                    setFilter("");
                    applyFilter("");
                  }}
                >
                  Clear filter
                </Button>
              )}
            </div>
          </form>
        </search>
      </div>
      {list.isPending ? (
        <div className="flex flex-col gap-2 p-5">
          <Skeleton className="h-8 w-full" />
          <Skeleton className="h-8 w-full" />
          <Skeleton className="h-8 w-full" />
        </div>
      ) : list.isError && list.data === undefined ? (
        selectorErrors.length > 0 ? null : (
          <div className="p-5">
            <ErrorPanel
              title="Could not load the streams"
              error={list.error}
              onRetry={() => void list.refetch()}
            />
          </div>
        )
      ) : channels.length === 0 ? (
        <EmptyStreams filtered={labels !== ""} />
      ) : (
        <>
          <StreamTable channels={channels} />
          <div className="flex flex-wrap items-center justify-between gap-3 border-t border-line px-5 py-3">
            <p role="status" className="text-sm text-muted">
              Showing {channels.length} {channels.length === 1 ? "stream" : "streams"}
              {list.hasNextPage ? ", more to load" : ""}
            </p>
            {list.hasNextPage && (
              <Button
                size="sm"
                disabled={list.isFetchingNextPage}
                onClick={() => void list.fetchNextPage()}
              >
                {list.isFetchingNextPage ? "Loading" : "Show more"}
              </Button>
            )}
          </div>
          {list.isFetchNextPageError && (
            <div className="px-5 pb-5">
              <ErrorPanel
                title="Could not load more streams"
                error={list.error}
                onRetry={() => void list.fetchNextPage()}
              />
            </div>
          )}
        </>
      )}
    </Card>
  );
}

function EmptyStreams({ filtered }: { filtered: boolean }) {
  const canWrite = useCan("channels:write");
  return (
    <div className="flex flex-col items-center gap-3 px-5 py-12 text-center">
      <Radio className="size-8 text-muted" aria-hidden="true" />
      <p className="font-medium">
        {filtered ? "No streams match these labels" : "No streams are monitored yet"}
      </p>
      <p className="max-w-md text-sm text-muted">
        {filtered
          ? "Check the filter, or clear it to see every stream."
          : "Streams you add appear here with their live status."}
      </p>
      {!filtered && canWrite && (
        <Link to="/streams/new" className={buttonVariants({ variant: "primary" })}>
          <Plus aria-hidden="true" />
          Add stream
        </Link>
      )}
    </div>
  );
}
