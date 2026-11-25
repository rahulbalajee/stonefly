/**
 * The live event stream (`GET /api/v1/events`, ADR 0017): one `EventSource` per tab, shared by
 * every page that shows status, keeping the status reads in the query cache current.
 *
 * - Views apply only when their version is higher than the one shown (`live-cache.ts`), and
 *   the status queries merge their reads the same way, so neither order of arrival can show
 *   an older status over a newer one.
 * - The stream resumes from the last event id it was sent. The browser's own reconnect only
 *   covers dropped connections: an error status (429 `too_many_streams`, 503) ends an
 *   `EventSource` for good, and so does the server's `closed`. So every drop is handled here
 *   the same way: close, wait a backoff, open a new stream with `?last_event_id=`.
 * - A `resync` means changes were lost: reload every status read, and keep the resync pending
 *   until each one a page shows has been read again, or refused for good (a 4xx such as a
 *   label selector the API will not take). Its id moves the cursor past the loss, so a later
 *   event id proves nothing about the reload. Reads no page shows are dropped instead of
 *   reloaded, so none is shown later from before the loss. A resync whose reload failed, or
 *   has not landed within 10 seconds, is shown as out of date rather than as reloading.
 * - A `status` or `channel` event the console cannot read or apply is treated the same way:
 *   its id has moved the cursor past it, so only a reload brings its change back.
 * - The stream is stale when nothing has shown it live for 30 seconds: no event at all (the
 *   server sends a heartbeat after every 15 quiet seconds), or heartbeats whose `live_as_of`
 *   stands still (the server has stopped hearing changes). Comparing `live_as_of` with the
 *   previous one, not with this machine's clock, keeps a skewed clock from faking staleness.
 *   A `ready` counts only when its `live_from` is newer than any view seen, like a heartbeat.
 * - A connection that carries nothing at all for 35 seconds is closed and reopened from the
 *   cursor: a half-open connection never reports an error.
 * - Both are checked every second against the wall clock, and again when the page is shown
 *   or the network comes back, so time a machine spent asleep counts.
 */

import type { InfiniteData, Query, QueryClient, QueryKey } from "@tanstack/react-query";
import {
  createContext,
  createElement,
  type ReactNode,
  use,
  useEffect,
  useSyncExternalStore,
} from "react";
import {
  ApiError,
  type ChannelChangeEvent,
  type ChannelStatus,
  type EndpointStatus,
  type StatusChangeEvent,
  type StatusChangePage,
  type StatusOverview,
  type StreamClosedEvent,
  type StreamClosedReason,
  type StreamHeartbeatEvent,
  type StreamReadyEvent,
} from "./client";
import {
  type Applied,
  applyChannelEvent,
  applyStatusEvent,
  applyToChannelStatus,
  applyToEndpointStatus,
  type ChannelMove,
  changeOf,
  prependChange,
  STATUS_RANK,
} from "./live-cache";
import { monitoringKeys, statusFilterOf } from "./monitoring";
import { HISTORY_PAGE_SIZE } from "./status";

export const EVENTS_PATH = "/api/v1/events";
/** Nothing has shown the stream live for this long: what is shown may be out of date. */
export const STALE_AFTER_MS = 30_000;
/**
 * A resync still reloading after this long is shown as out of date, not as reloading: a
 * reload that keeps failing (a database failover answering 503) backs off up to 30 s, and
 * the page must not look merely busy all that time.
 */
export const RESYNC_OVERDUE_MS = 10_000;
/**
 * Nothing at all, not even a heartbeat (due after every 15 quiet seconds), for this long: the
 * connection is not trusted any more and a new one resumes from the cursor. A half-open TCP
 * connection (a Wi-Fi roam, a NAT or load balancer that dropped its state, a laptop waking)
 * never fires `error`, and the browser notices it only minutes later.
 */
export const SILENT_RECONNECT_MS = 35_000;
/**
 * A stream that stayed open this long (a heartbeat's gap) resets the reconnect backoff when
 * it drops. One that a server opens and ends at once (`slow_consumer` after a large replay,
 * a hub that keeps going stale) must keep backing off, not be retried every second.
 */
export const STABLE_OPEN_MS = 15_000;
/** Nothing at all for this long, a heartbeat's gap and some: the connection has gone quiet. */
const QUIET_AFTER_MS = 20_000;
/**
 * Staleness and silence are checked on this beat against the wall clock, not by one long
 * timer: a timer does not count the time a machine spent asleep, and the wall clock does.
 */
const CHECK_EVERY_MS = 1_000;
const BACKOFF_FIRST_MS = 1_000;
const BACKOFF_MAX_MS = 30_000;
/** Pages swap on navigation; keep the stream through that instead of reconnecting. */
const IDLE_CLOSE_MS = 60_000;
/** Events about streams the overview has not loaded change its counts: read them again. */
const OVERVIEW_REFRESH_MS = 2_000;

/** The part of `EventSource` this uses, so tests can play the server. */
export interface EventSourceLike {
  readonly readyState: number;
  addEventListener(type: string, listener: (event: MessageEvent<string>) => void): void;
  close(): void;
}

export interface LiveEventsOptions {
  queryClient: QueryClient;
  createSource: (url: string) => EventSourceLike;
  /** Spreads reconnects over the backoff range, so a restart does not bring every tab back at once. */
  random?: () => number;
  /**
   * Calls `check` whenever time may have passed unseen: the page is shown again, or the
   * network is back. Returns a function that stops it. The browser's events by default.
   */
  watchWakeups?: (check: () => void) => () => void;
}

/** The page shown again, or the network back: a timer may have slept through either. */
function browserWakeups(check: () => void): () => void {
  if (typeof document === "undefined" || typeof window === "undefined") return () => {};
  document.addEventListener("visibilitychange", check);
  window.addEventListener("online", check);
  return () => {
    document.removeEventListener("visibilitychange", check);
    window.removeEventListener("online", check);
  };
}

export type Connection = "idle" | "connecting" | "open" | "reconnecting";

export interface LiveSnapshot {
  connection: Connection;
  /** A page that shows status follows the stream now (it stays open a while after). */
  following: boolean;
  /** Nothing has shown the stream live for `STALE_AFTER_MS`. */
  stale: boolean;
  /** When something last showed the stream live, on this machine's clock (ms). */
  lastLiveAt: number | undefined;
  /**
   * Up to when what the events showed is known complete, on this machine's clock (ms): the
   * last proof of life, except that it holds still while a resync is pending (changes were
   * lost), and moves to the reload's start when one lands.
   */
  asOf: number | undefined;
  /** How far the server says its view is complete, RFC 3339. */
  liveAsOf: string | undefined;
  /** A `resync` came and no reload has succeeded since. */
  resyncPending: boolean;
  /**
   * The pending resync's reload has failed once, or has taken `RESYNC_OVERDUE_MS`: what is
   * shown is known to miss changes, so the page warns as it does when stale.
   */
  resyncOverdue: boolean;
  /**
   * The open connection has carried nothing at all for a while, not even a heartbeat: the
   * connection itself may be lost, not the server's view (it is reopened after
   * `SILENT_RECONNECT_MS`).
   */
  silent: boolean;
  /** Why the server last ended the stream. */
  lastClosedReason: StreamClosedReason | undefined;
}

const IDLE: LiveSnapshot = {
  connection: "idle",
  following: false,
  stale: false,
  lastLiveAt: undefined,
  asOf: undefined,
  liveAsOf: undefined,
  resyncPending: false,
  resyncOverdue: false,
  silent: false,
  lastClosedReason: undefined,
};

function parse<T>(event: MessageEvent<string>): T | undefined {
  try {
    return JSON.parse(event.data) as T;
  } catch {
    // A malformed event cannot be applied; the next read or resync makes up for it.
    return undefined;
  }
}

/**
 * A refusal for good: a 4xx other than 408 and 429, such as a label selector the API will not
 * take or a stream deleted since. Reading it again changes nothing, and it shows no status
 * from before a loss, so a resync's reload takes it as that read's answer. A server error,
 * a timeout or a rate limit may work next time, and is no answer.
 */
function isRefusal(error: unknown): boolean {
  return (
    error instanceof ApiError &&
    error.status >= 400 &&
    error.status !== 408 &&
    // 429 and every 5xx.
    !error.isTransient
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  // An array passes too, and then fails on its missing fields.
  return typeof value === "object" && value !== null;
}

function isStatus(value: unknown): boolean {
  return typeof value === "string" && Object.hasOwn(STATUS_RANK, value);
}

/** A view the cache can apply: a known status and its version (and an endpoint's reason). */
function isView(value: unknown, withReason: boolean): boolean {
  return (
    isRecord(value) &&
    isStatus(value["status"]) &&
    typeof value["version"] === "number" &&
    (!withReason || typeof value["reason"] === "string")
  );
}

/**
 * The fields of a `status` event the console relies on, checked rather than assumed: a
 * schema drift would otherwise be applied as `undefined` and silently compare as older.
 */
function isStatusEvent(data: unknown): boolean {
  return (
    isRecord(data) &&
    typeof data["id"] === "string" &&
    typeof data["channel_id"] === "string" &&
    typeof data["endpoint_id"] === "string" &&
    typeof data["at"] === "string" &&
    isStatus(data["from"]) &&
    isStatus(data["to"]) &&
    isView(data["endpoint"], true) &&
    isView(data["channel"], false)
  );
}

function isChannelEvent(data: unknown): boolean {
  return (
    isRecord(data) &&
    typeof data["id"] === "string" &&
    typeof data["channel_id"] === "string" &&
    isView(data["channel"], false)
  );
}

type Timer = ReturnType<typeof setTimeout>;
type Overview = InfiniteData<StatusOverview, string | undefined>;

export class LiveEvents {
  private readonly client: QueryClient;
  private readonly createSource: (url: string) => EventSourceLike;
  private readonly random: () => number;
  private readonly watchWakeups: (check: () => void) => () => void;

  private source: EventSourceLike | undefined;
  private cursor: string | undefined;
  private failures = 0;
  /** When the open stream said `ready`; undefined while none is open. */
  private openSince: number | undefined;
  private users = 0;
  /** When the current wait for proof of life began: a start, or the last proof. */
  private liveSince: number | undefined;
  private newestLiveAsOf = Number.NEGATIVE_INFINITY;
  /** When the open connection last carried anything, or opened. */
  private lastEventAt = 0;
  /** Bumped by every resync and every drop while one is pending: a reload of an older one proves nothing. */
  private resyncGeneration = 0;
  private resyncFailures = 0;
  /** When the pending resync began, for `resyncOverdue`. */
  private resyncSince: number | undefined;

  private reconnectTimer: Timer | undefined;
  private idleTimer: Timer | undefined;
  private checkTimer: ReturnType<typeof setInterval> | undefined;
  private unwatchWakeups: (() => void) | undefined;
  private overviewTimer: Timer | undefined;
  private resyncTimer: Timer | undefined;
  private overdueTimer: Timer | undefined;

  private snapshot: LiveSnapshot = IDLE;
  private readonly listeners = new Set<() => void>();
  private readonly moveListeners = new Set<(move: ChannelMove) => void>();

  constructor({
    queryClient,
    createSource,
    random = Math.random,
    watchWakeups = browserWakeups,
  }: LiveEventsOptions) {
    this.client = queryClient;
    this.createSource = createSource;
    this.random = random;
    this.watchWakeups = watchWakeups;
  }

  // ---- for React ----------------------------------------------------------------------------

  readonly subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  };

  readonly getSnapshot = (): LiveSnapshot => this.snapshot;

  /** Calls `listener` whenever a shown stream's status moves. */
  onChannelMove(listener: (move: ChannelMove) => void): () => void {
    this.moveListeners.add(listener);
    return () => this.moveListeners.delete(listener);
  }

  /** A page that shows status follows the stream until the returned function is called. */
  acquire(): () => void {
    this.users += 1;
    clearTimeout(this.idleTimer);
    this.idleTimer = undefined;
    this.set({ following: true });
    if (this.source === undefined && this.reconnectTimer === undefined) this.connect();
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.users -= 1;
      if (this.users === 0) {
        this.set({ following: false });
        this.idleTimer = setTimeout(() => this.stop(), IDLE_CLOSE_MS);
      }
    };
  }

  /** Closes the stream and forgets every timer. The cursor stays, to resume from later. */
  stop(): void {
    this.source?.close();
    this.source = undefined;
    for (const timer of [
      this.reconnectTimer,
      this.idleTimer,
      this.overviewTimer,
      this.resyncTimer,
      this.overdueTimer,
    ]) {
      clearTimeout(timer);
    }
    clearInterval(this.checkTimer);
    this.unwatchWakeups?.();
    this.reconnectTimer = undefined;
    this.idleTimer = undefined;
    this.checkTimer = undefined;
    this.unwatchWakeups = undefined;
    this.overviewTimer = undefined;
    this.resyncTimer = undefined;
    this.overdueTimer = undefined;
    this.liveSince = undefined;
    this.openSince = undefined;
    this.set({ connection: "idle", stale: false, silent: false });
  }

  // ---- the connection -------------------------------------------------------------------------

  private set(changes: Partial<LiveSnapshot>): void {
    const next = { ...this.snapshot, ...changes };
    const keys = Object.keys(changes) as (keyof LiveSnapshot)[];
    if (keys.every((key) => next[key] === this.snapshot[key])) return;
    this.snapshot = next;
    for (const listener of this.listeners) listener();
  }

  private connect(): void {
    this.reconnectTimer = undefined;
    const url =
      this.cursor === undefined
        ? EVENTS_PATH
        : `${EVENTS_PATH}?last_event_id=${encodeURIComponent(this.cursor)}`;
    // Resuming is the browser's own `Last-Event-ID` on a new stream; a fresh stream has none.
    const resuming = this.cursor !== undefined;
    const source = this.createSource(url);
    this.source = source;
    this.lastEventAt = Date.now();
    if (this.liveSince === undefined) this.liveSince = Date.now();
    this.set({
      connection: this.snapshot.lastLiveAt === undefined ? "connecting" : "reconnecting",
    });
    this.checkTimer ??= setInterval(() => this.check(), CHECK_EVERY_MS);
    this.unwatchWakeups ??= this.watchWakeups(() => this.check());
    this.check();
    // A resync left pending when the stream was last stopped still has to come due.
    this.watchResync();

    const on = <T>(type: string, handle: (data: T) => void, valid?: (data: unknown) => boolean) =>
      source.addEventListener(type, (event) => {
        if (this.source !== source) return;
        // Anything at all, a heartbeat whose view stands still included, shows the
        // connection itself still carries data.
        this.lastEventAt = Date.now();
        // An event without an id reports the last one this connection was sent; on a new
        // connection that is none, and the cursor stays where it was.
        if (event.lastEventId !== "") this.cursor = event.lastEventId;
        const data = parse<T>(event);
        if (valid === undefined) {
          if (data !== undefined) handle(data);
        } else if (data !== undefined && valid(data)) {
          try {
            handle(data);
          } catch {
            this.lost();
          }
        } else {
          this.lost();
        }
        this.check();
      });
    on<StreamReadyEvent>("ready", (data) => this.ready(data, resuming));
    // A change event the console cannot read or apply is lost, and the cursor has already
    // moved past it: see `lost`. Other events carry no change to lose.
    on<StatusChangeEvent>("status", (data) => this.status(data), isStatusEvent);
    on<ChannelChangeEvent>("channel", (data) => this.channel(data), isChannelEvent);
    on<StreamHeartbeatEvent>("heartbeat", (data) => this.heartbeat(data.live_as_of));
    on<{ reason: string }>("resync", () => this.resync());
    on<StreamClosedEvent>("closed", (data) => this.dropped(data.reason));
    source.addEventListener("error", () => {
      if (this.source === source) this.dropped(undefined);
    });
  }

  private dropped(reason: StreamClosedReason | undefined): void {
    this.source?.close();
    this.source = undefined;
    if (this.snapshot.resyncPending) {
      // The stream dropped before the reload landed: reload again once it is back.
      this.resyncGeneration += 1;
      clearTimeout(this.resyncTimer);
    }
    if (this.openSince !== undefined && Date.now() - this.openSince >= STABLE_OPEN_MS) {
      this.failures = 0;
    }
    this.openSince = undefined;
    const delay = this.backoff(this.failures);
    this.failures += 1;
    this.reconnectTimer = setTimeout(() => this.connect(), delay);
    this.set({
      connection: this.snapshot.lastLiveAt === undefined ? "connecting" : "reconnecting",
      ...(reason === undefined ? {} : { lastClosedReason: reason }),
    });
  }

  /** Doubles from a second to 30 seconds, drawn from the upper half of the range. */
  private backoff(failures: number): number {
    const ceiling = Math.min(BACKOFF_MAX_MS, BACKOFF_FIRST_MS * 2 ** failures);
    return Math.round(ceiling * (0.5 + this.random() * 0.5));
  }

  // ---- staleness ----------------------------------------------------------------------------

  /** Something showed the stream live now. */
  private proof(): void {
    const now = Date.now();
    this.liveSince = now;
    // While a resync is pending the stream is live but what it showed misses changes.
    this.set({ lastLiveAt: now, ...(this.snapshot.resyncPending ? {} : { asOf: now }) });
    this.check();
  }

  /**
   * Compares the wall clock with the last proof of life and the last thing the connection
   * carried. Runs every second, on every event, and when the page is shown again or the
   * network comes back, so the time a machine slept counts.
   */
  private check(): void {
    const now = Date.now();
    const quietFor = now - this.lastEventAt;
    if (this.source !== undefined && quietFor >= SILENT_RECONNECT_MS) {
      // Resumes from the cursor like any drop: the server replays what was missed.
      this.dropped(undefined);
    }
    this.set({
      stale: now - (this.liveSince ?? now) > STALE_AFTER_MS,
      silent: this.source !== undefined && quietFor > QUIET_AFTER_MS,
    });
  }

  private liveAsOf(at: string): void {
    const ms = Date.parse(at);
    this.set({ liveAsOf: at });
    // A server that has heard nothing new since the last heartbeat proves nothing.
    if (Number.isNaN(ms) || ms <= this.newestLiveAsOf) return;
    this.newestLiveAsOf = ms;
    this.proof();
  }

  // ---- events -------------------------------------------------------------------------------

  private ready(data: StreamReadyEvent, resuming: boolean): void {
    // The backoff is reset only once this stream has stayed open a while (`dropped`).
    this.openSince = Date.now();
    this.set({ connection: "open" });
    // An open stream alone proves nothing: a replica whose own view stopped up to 30 s ago
    // still opens one. Only a view newer than any seen counts, as for a heartbeat.
    this.liveAsOf(data.live_from);
    if (this.snapshot.resyncPending) {
      void this.reload(this.resyncGeneration);
    } else if (!resuming) {
      // A fresh stream follows changes from now on: a read sent before it may have missed
      // some, even one still on its way (so cancel it rather than wait for it). A resumed
      // stream is replayed what it missed instead.
      void this.client
        .cancelQueries({ queryKey: monitoringKeys.status })
        .then(() => this.client.invalidateQueries({ queryKey: monitoringKeys.status }));
    }
  }

  private heartbeat(liveAsOf: string): void {
    this.liveAsOf(liveAsOf);
  }

  private status(event: StatusChangeEvent): void {
    this.proof();
    let moved = this.applyEverywhere(event, (overview) => applyStatusEvent(overview, event));
    this.write<EndpointStatus>(monitoringKeys.endpointStatus(event.endpoint_id), (shown) => {
      if (shown === undefined) return shown;
      const next = applyToEndpointStatus(shown, event);
      if (next !== shown) moved = true;
      return next;
    });
    this.write<InfiniteData<StatusChangePage, string | undefined>>(
      monitoringKeys.statusChanges(event.endpoint_id),
      (shown) =>
        shown === undefined ? shown : prependChange(shown, changeOf(event), HISTORY_PAGE_SIZE),
    );
    // The checks and the evidence behind a new status come with reads only. A replayed event
    // that moves nothing costs no read.
    if (moved) {
      for (const queryKey of [
        monitoringKeys.channelStatus(event.channel_id),
        monitoringKeys.endpointStatus(event.endpoint_id),
        monitoringKeys.endpointHistory(event.endpoint_id),
      ]) {
        void this.client.invalidateQueries({ queryKey });
      }
    }
  }

  private channel(event: ChannelChangeEvent): void {
    this.proof();
    this.applyEverywhere(event, (overview) => applyChannelEvent(overview, event));
    // An endpoint was deleted: the lists that held it are read again.
    void this.client.invalidateQueries({
      queryKey: monitoringKeys.channelStatus(event.channel_id),
    });
    this.refreshOverviewSoon();
  }

  /**
   * Applies an event to every overview and to the stream's own status. Returns whether any
   * view moved. Overviews that do not hold the stream (or not the endpoint the event is
   * about), and overviews filtered by status that a row moves out of, are read again
   * shortly: the first for their counts and rows, the second so the row leaves the list.
   * A stream page that lacks the endpoint is read again at once.
   */
  private applyEverywhere(
    event: StatusChangeEvent | ChannelChangeEvent,
    toOverview: (overview: Overview) => Applied<Overview>,
  ): boolean {
    const moves = new Map<string, ChannelMove>();
    let reread = false;
    let moved = false;
    for (const [key, data] of this.client.getQueriesData<Overview>({
      queryKey: monitoringKeys.statusOverviews,
    })) {
      if (data === undefined) continue;
      const applied = toOverview(data);
      if (!applied.found) reread = true;
      if (applied.data !== data) {
        moved = true;
        this.write<Overview>(key, () => applied.data);
      }
      const filter = statusFilterOf(key);
      for (const move of applied.moves) {
        moves.set(move.channelId, move);
        if (filter !== undefined && !filter.includes(move.to)) reread = true;
      }
    }
    let channelMissing = false;
    this.write<ChannelStatus>(monitoringKeys.channelStatus(event.channel_id), (shown) => {
      if (shown === undefined) return shown;
      const applied = applyToChannelStatus(shown, event);
      if (applied.data !== shown) moved = true;
      if (!applied.found) channelMissing = true;
      for (const move of applied.moves) moves.set(move.channelId, move);
      return applied.data;
    });
    if (reread) this.refreshOverviewSoon();
    if (channelMissing) {
      void this.client.invalidateQueries({
        queryKey: monitoringKeys.channelStatus(event.channel_id),
      });
    }
    for (const move of moves.values()) {
      for (const listener of this.moveListeners) listener(move);
    }
    return moved;
  }

  private refreshOverviewSoon(): void {
    if (this.overviewTimer !== undefined) return;
    this.overviewTimer = setTimeout(() => {
      this.overviewTimer = undefined;
      void this.client.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    }, OVERVIEW_REFRESH_MS);
  }

  /**
   * Writes what an event changed into a cached read, keeping the read's own time: a query's
   * `dataUpdatedAt` says when the server was last read, and both a resync's end and the
   * "as of" a page shows while not live rely on it. An event is not a read: during a resync
   * it carries one change while the ones lost are still missing.
   */
  private write<T>(key: QueryKey, update: (shown: T | undefined) => T | undefined): void {
    const readAt = this.client.getQueryState(key)?.dataUpdatedAt;
    this.client.setQueryData<T>(
      key,
      update,
      readAt === undefined ? undefined : { updatedAt: readAt },
    );
  }

  /** The server's `resync`: changes were lost on its side. */
  private resync(): void {
    // Pending first, so the proof this event is does not move `asOf` past the loss.
    this.set({ resyncPending: true });
    this.proof();
    this.startResync();
  }

  /**
   * A change event this console could not read or apply (malformed, or of a shape it does not
   * know). Its id has already moved the cursor past it, so no resume brings it back: reload
   * what is shown, exactly as for the server's own `resync`. It proves nothing about the
   * server's view, so it is no proof of life.
   */
  private lost(): void {
    this.set({ resyncPending: true });
    this.startResync();
  }

  private startResync(): void {
    this.resyncGeneration += 1;
    this.resyncFailures = 0;
    clearTimeout(this.resyncTimer);
    // The wait counts from the first resync of a run: a server that keeps sending them must
    // not keep the page looking merely busy.
    this.resyncSince ??= Date.now();
    this.watchResync();
    void this.reload(this.resyncGeneration);
  }

  /** Marks the pending resync overdue once it has waited `RESYNC_OVERDUE_MS`. */
  private watchResync(): void {
    clearTimeout(this.overdueTimer);
    this.overdueTimer = undefined;
    if (!this.snapshot.resyncPending || this.snapshot.resyncOverdue) return;
    const left = (this.resyncSince ?? Date.now()) + RESYNC_OVERDUE_MS - Date.now();
    if (left <= 0) {
      this.set({ resyncOverdue: true });
      return;
    }
    this.overdueTimer = setTimeout(() => this.watchResync(), left);
  }

  /** Reloads every status read; only a success of the newest generation ends the resync. */
  private async reload(generation: number): Promise<void> {
    const started = Date.now();
    // The reads that answer from here on. Taken from the fetches themselves, not from times
    // or from the refetch's promise: that settles at once for a read paused offline, an
    // event's write is no read (`write`), and one read that keeps failing must not hold
    // every other page's resync.
    const answers = new Set<Query>();
    const stopWatching = this.client.getQueryCache().subscribe((event) => {
      if (event.type !== "updated") return;
      const { action } = event;
      if (
        (action.type === "success" && action.manual !== true) ||
        (action.type === "error" && isRefusal(action.error))
      ) {
        answers.add(event.query);
      }
    });
    try {
      // A read no page shows now would be shown from before the loss when a page opens it
      // later, with no reload pending for it. Dropping it makes that page read afresh.
      this.client.removeQueries({ queryKey: monitoringKeys.status, type: "inactive" });
      await this.client.invalidateQueries({ queryKey: monitoringKeys.status, refetchType: "none" });
      await this.client.refetchQueries({ queryKey: monitoringKeys.status, type: "active" });
      const unread = this.client
        .getQueryCache()
        .findAll({ queryKey: monitoringKeys.status, type: "active" })
        .filter((query) => !answers.has(query));
      if (unread.length > 0) {
        throw new Error(`${unread.length} status reads have not been read again yet`);
      }
      if (generation !== this.resyncGeneration) return;
      this.resyncFailures = 0;
      this.resyncSince = undefined;
      clearTimeout(this.overdueTimer);
      this.overdueTimer = undefined;
      this.set({ resyncPending: false, resyncOverdue: false, asOf: started });
    } catch {
      // One failed reload is enough to say what is shown misses changes: the retry backs
      // off up to 30 s.
      if (this.snapshot.resyncPending) this.set({ resyncOverdue: true });
      if (generation !== this.resyncGeneration || this.source === undefined) return;
      const delay = this.backoff(this.resyncFailures);
      this.resyncFailures += 1;
      this.resyncTimer = setTimeout(() => void this.reload(generation), delay);
    } finally {
      stopWatching();
    }
  }
}

const LiveEventsContext = createContext<LiveEvents | null>(null);

export function LiveEventsProvider({ live, children }: { live: LiveEvents; children: ReactNode }) {
  // createElement keeps this module plain TypeScript, under the name the plan gives it.
  return createElement(LiveEventsContext.Provider, { value: live }, children);
}

export function useLiveEventsClient(): LiveEvents {
  const live = use(LiveEventsContext);
  if (live === null) throw new Error("useLiveEvents must be used inside <LiveEventsProvider>");
  return live;
}

/**
 * Follows the live stream while the calling component is mounted (and `enabled`), and returns
 * its state. Every caller shares the one stream.
 */
export function useLiveEvents(enabled = true): LiveSnapshot {
  const live = useLiveEventsClient();
  useEffect(() => (enabled ? live.acquire() : undefined), [live, enabled]);
  const snapshot = useSyncExternalStore(live.subscribe, live.getSnapshot);
  return enabled ? snapshot : IDLE;
}

const subscribeToNothing = () => () => {};
const idleSnapshot = () => IDLE;

/**
 * The stream's state without following it, for the app header: the pages that show status
 * follow the stream (`following`), and the header says how live they are. Idle outside a
 * `<LiveEventsProvider>`.
 */
export function useLiveStatus(): LiveSnapshot {
  const live = use(LiveEventsContext);
  return useSyncExternalStore(
    live?.subscribe ?? subscribeToNothing,
    live?.getSnapshot ?? idleSnapshot,
  );
}
