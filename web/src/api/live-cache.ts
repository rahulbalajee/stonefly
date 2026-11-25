/**
 * Version-aware updates of the status reads held in the query cache (ADR 0017).
 *
 * A view (an endpoint's or a channel's status, since and reason) reaches the console from two
 * places, reads and events, in any order: an event read before an overview can arrive after
 * it, and a replay read now goes out before deliveries read a moment earlier. Every view
 * carries its row's version, which moves whenever what the view shows moves. So the rule is
 * the same everywhere: show a view only when its version is higher than the one shown. Change
 * history (from, to, at, reason) is not a view; it always applies.
 *
 * These functions are pure, so the cache rules are tested without a stream or a renderer.
 * They return the input unchanged (the same object) when nothing applies, so React Query keeps
 * its references and nothing re-renders.
 */

import type { InfiniteData } from "@tanstack/react-query";
import type {
  ChannelChangeEvent,
  ChannelOverview,
  ChannelStatus,
  EndpointStatus,
  Status,
  StatusChange,
  StatusChangeEvent,
  StatusChangePage,
  StatusCounts,
  StatusOverview,
} from "./client";

type Paged<T> = InfiniteData<T, string | undefined>;

/** "Worst of", as the server ranks it: down, degraded, up, then unknown (says nothing). */
export const STATUS_RANK: Readonly<Record<Status, number>> = {
  unknown: 0,
  up: 1,
  degraded: 2,
  down: 3,
};

interface EndpointView {
  status: Status;
  reason: string;
  since?: string | null;
  version: number;
}

interface ChannelView {
  status: Status;
  since?: string | null;
  version: number;
}

interface EndpointLike extends EndpointView {
  id: string;
  name: string;
}

interface ChannelLike<E extends EndpointLike> extends ChannelView {
  id: string;
  name: string;
  reason: string;
  endpoints: E[];
}

/** A shown stream whose status moved, for announcing it. */
export interface ChannelMove {
  channelId: string;
  name: string;
  from: Status;
  to: Status;
}

export interface Applied<T> {
  data: T;
  /** The event's channel is in the data, so its counts could be kept exact. */
  found: boolean;
  /** Channels whose shown status moved. */
  moves: ChannelMove[];
}

/** The endpoint a channel takes its status and reason from: the worst, the first of equals. */
export function worstEndpoint<E extends { status: Status }>(
  endpoints: readonly E[],
): E | undefined {
  let worst: E | undefined;
  for (const endpoint of endpoints) {
    if (worst === undefined || STATUS_RANK[endpoint.status] > STATUS_RANK[worst.status]) {
      worst = endpoint;
    }
  }
  return worst;
}

/** Why a channel has its status, worded as the server words it. */
export function channelReason(endpoints: readonly EndpointLike[]): string {
  const worst = worstEndpoint(endpoints);
  return worst === undefined ? "no endpoints" : `${worst.name}: ${worst.reason}`;
}

function withEndpointView<E extends EndpointLike>(endpoint: E, view: EndpointView): E {
  return {
    ...endpoint,
    status: view.status,
    reason: view.reason,
    since: view.since ?? null,
    version: view.version,
  };
}

function withChannelView<C extends ChannelView>(channel: C, view: ChannelView): C {
  return { ...channel, status: view.status, since: view.since ?? null, version: view.version };
}

/**
 * Applies an endpoint's view (when `endpointId` is given) and the channel's view to one channel,
 * each only when newer. The channel's reason follows its endpoints, since an event carries none.
 */
function applyViews<E extends EndpointLike, C extends ChannelLike<E>>(
  channel: C,
  endpointId: string | undefined,
  endpoint: EndpointView | undefined,
  view: ChannelView,
): C {
  let endpoints = channel.endpoints;
  if (endpointId !== undefined && endpoint !== undefined) {
    const index = endpoints.findIndex((e) => e.id === endpointId);
    const shown = endpoints[index];
    if (shown !== undefined && endpoint.version > shown.version) {
      endpoints = endpoints.with(index, withEndpointView(shown, endpoint));
    }
  }
  const channelNewer = view.version > channel.version;
  if (!channelNewer && endpoints === channel.endpoints) return channel;
  const next = channelNewer ? withChannelView(channel, view) : { ...channel };
  next.endpoints = endpoints;
  if (endpoints !== channel.endpoints) next.reason = channelReason(endpoints);
  return next;
}

function moveCounts(counts: StatusCounts, from: Status, to: Status): StatusCounts {
  if (from === to) return counts;
  return { ...counts, [from]: Math.max(0, counts[from] - 1), [to]: counts[to] + 1 };
}

/**
 * Applies a channel's views across an overview's pages. The counts shown are the first
 * page's; a row that moves moves them too, which keeps them exact for every shown row.
 * `holds` says whether a row has what the event is about: a row read before an endpoint was
 * added lacks it, and its reason, strip and lag would stay the old endpoints' with no read
 * to follow, so such a row is not found.
 */
function applyToOverview(
  overview: Paged<StatusOverview>,
  channelId: string,
  update: (row: ChannelOverview) => ChannelOverview,
  holds: (row: ChannelOverview) => boolean = () => true,
): Applied<Paged<StatusOverview>> {
  let found = false;
  const moves: ChannelMove[] = [];
  let changed = false;
  const pages = overview.pages.map((page) => {
    let pageChanged = false;
    const items = page.items.map((row) => {
      if (row.id !== channelId) return row;
      if (holds(row)) found = true;
      const next = update(row);
      if (next === row) return row;
      pageChanged = true;
      if (next.status !== row.status) {
        moves.push({ channelId, name: row.name, from: row.status, to: next.status });
      }
      return next;
    });
    if (!pageChanged) return page;
    changed = true;
    return { ...page, items };
  });
  if (!changed) return { data: overview, found, moves };
  const [first, ...rest] = pages;
  if (first === undefined) return { data: overview, found, moves };
  let counts = first.counts;
  for (const move of moves) counts = moveCounts(counts, move.from, move.to);
  return { data: { ...overview, pages: [{ ...first, counts }, ...rest] }, found, moves };
}

export function applyStatusEvent(
  overview: Paged<StatusOverview>,
  event: StatusChangeEvent,
): Applied<Paged<StatusOverview>> {
  return applyToOverview(
    overview,
    event.channel_id,
    (row) => applyViews(row, event.endpoint_id, event.endpoint, event.channel),
    (row) => row.endpoints.some((e) => e.id === event.endpoint_id),
  );
}

export function applyChannelEvent(
  overview: Paged<StatusOverview>,
  event: ChannelChangeEvent,
): Applied<Paged<StatusOverview>> {
  return applyToOverview(overview, event.channel_id, (row) =>
    applyViews(row, undefined, undefined, event.channel),
  );
}

/**
 * A stream's own status (its detail page). Not found, like an overview row, when it lacks the
 * event's endpoint: it was read before the endpoint was added.
 */
export function applyToChannelStatus(
  channel: ChannelStatus,
  event: StatusChangeEvent | ChannelChangeEvent,
): Applied<ChannelStatus> {
  if (event.channel_id !== channel.id) return { data: channel, found: false, moves: [] };
  const next =
    "endpoint" in event
      ? applyViews(channel, event.endpoint_id, event.endpoint, event.channel)
      : applyViews(channel, undefined, undefined, event.channel);
  const moves =
    next.status === channel.status
      ? []
      : [{ channelId: channel.id, name: channel.name, from: channel.status, to: next.status }];
  const found = !("endpoint" in event) || channel.endpoints.some((e) => e.id === event.endpoint_id);
  return { data: next, found, moves };
}

/** One endpoint's status. */
export function applyToEndpointStatus(
  endpoint: EndpointStatus,
  event: StatusChangeEvent,
): EndpointStatus {
  if (event.endpoint_id !== endpoint.id || event.endpoint.version <= endpoint.version) {
    return endpoint;
  }
  return withEndpointView(endpoint, event.endpoint);
}

/**
 * A fresh read of one channel against what is shown: the read wins, except views the shown
 * data holds at a higher version (applied from events the read predates).
 */
function mergeChannel<E extends EndpointLike, C extends ChannelLike<E>>(shown: C, fresh: C): C {
  let keptEndpoint = false;
  const endpoints = fresh.endpoints.map((endpoint) => {
    const old = shown.endpoints.find((e) => e.id === endpoint.id);
    if (old === undefined || old.version <= endpoint.version) return endpoint;
    keptEndpoint = true;
    return withEndpointView(endpoint, old);
  });
  const keepChannel = shown.version > fresh.version;
  if (!keepChannel && !keptEndpoint) return fresh;
  const next = keepChannel ? withChannelView(fresh, shown) : { ...fresh };
  next.endpoints = endpoints;
  if (keptEndpoint) next.reason = channelReason(endpoints);
  return next;
}

/** `structuralSharing` for the overview: a read never takes back a newer view. */
export function mergeOverview(
  shown: Paged<StatusOverview> | undefined,
  fresh: Paged<StatusOverview>,
): Paged<StatusOverview> {
  if (shown === undefined) return fresh;
  const old = new Map<string, ChannelOverview>();
  for (const page of shown.pages) for (const row of page.items) old.set(row.id, row);
  const moves: [Status, Status][] = [];
  let changed = false;
  const pages = fresh.pages.map((page) => {
    let pageChanged = false;
    const items = page.items.map((row) => {
      const before = old.get(row.id);
      if (before === undefined) return row;
      const merged = mergeChannel(before, row);
      if (merged === row) return row;
      pageChanged = true;
      if (merged.status !== row.status) moves.push([row.status, merged.status]);
      return merged;
    });
    if (!pageChanged) return page;
    changed = true;
    return { ...page, items };
  });
  if (!changed) return fresh;
  const [first, ...rest] = pages;
  if (first === undefined) return fresh;
  let counts = first.counts;
  for (const [from, to] of moves) counts = moveCounts(counts, from, to);
  return { ...fresh, pages: [{ ...first, counts }, ...rest] };
}

export function mergeChannelStatus(
  shown: ChannelStatus | undefined,
  fresh: ChannelStatus,
): ChannelStatus {
  return shown === undefined || shown.id !== fresh.id ? fresh : mergeChannel(shown, fresh);
}

export function mergeEndpointStatus(
  shown: EndpointStatus | undefined,
  fresh: EndpointStatus,
): EndpointStatus {
  if (shown === undefined || shown.id !== fresh.id || shown.version <= fresh.version) return fresh;
  return withEndpointView(fresh, shown);
}

/**
 * Adds a change to an endpoint's history (newest first) unless it is there already. History
 * always applies: a replayed change older than the view shown still happened.
 *
 * The first page keeps `pageSize` items: a page left open on a wall, with a flapping endpoint,
 * would otherwise grow by one item per change for days. What falls off is older than the rest
 * of the page, and the query's own refetch brings the paging back in line with the server.
 */
export function prependChange(
  history: Paged<StatusChangePage>,
  change: StatusChange,
  pageSize: number,
): Paged<StatusChangePage> {
  if (history.pages.some((page) => page.items.some((c) => c.id === change.id))) return history;
  const [first, ...rest] = history.pages;
  if (first === undefined) return history;
  const items = [change, ...first.items]
    .sort((a, b) => Date.parse(b.at) - Date.parse(a.at))
    .slice(0, pageSize);
  // Older than the whole of a full page: it belongs further down, where reads bring it.
  if (!items.includes(change)) return history;
  return { ...history, pages: [{ ...first, items }, ...rest] };
}

/** The history entry of a status event: the change without the views. */
export function changeOf(event: StatusChangeEvent): StatusChange {
  return {
    id: event.id,
    endpoint_id: event.endpoint_id,
    channel_id: event.channel_id,
    from: event.from,
    to: event.to,
    at: event.at,
    reason: event.reason,
    source: event.source,
    recorded_at: event.recorded_at,
  };
}
