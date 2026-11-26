/**
 * A stand-in for the browser's `EventSource`, for tests: the test plays the server, sending
 * events and dropping the connection when it likes.
 *
 * Like a browser, it remembers the last id it was sent on this connection and reports it on
 * every event, ids or not; a new connection starts with none.
 *
 * Relative imports only: Playwright loads this file without the `@/` alias.
 */

import type { EventSourceLike } from "../api/events";

type Listener = (event: MessageEvent<string>) => void;

export class FakeEventSource implements EventSourceLike {
  readyState = 0;
  readonly url: string;
  private readonly listeners = new Map<string, Set<Listener>>();
  private lastId = "";

  constructor(url: string) {
    this.url = url;
  }

  /** The `last_event_id` the client resumed from, or null on a fresh stream. */
  get resumedFrom(): string | null {
    return new URL(this.url, "http://stonefly.test").searchParams.get("last_event_id");
  }

  get closed(): boolean {
    return this.readyState === 2;
  }

  addEventListener(type: string, listener: Listener): void {
    const set = this.listeners.get(type) ?? new Set();
    set.add(listener);
    this.listeners.set(type, set);
  }

  removeEventListener(type: string, listener: Listener): void {
    this.listeners.get(type)?.delete(listener);
  }

  close(): void {
    this.readyState = 2;
  }

  /** The server sends an event; `id` moves the connection's last event id. */
  emit(type: string, data: unknown, id?: string): void {
    this.emitRaw(type, JSON.stringify(data), id);
  }

  /** The server sends an event whose data is `text` as is, JSON or not. */
  emitRaw(type: string, text: string, id?: string): void {
    if (this.closed) throw new Error(`emit(${type}) on a closed event source`);
    this.readyState = 1;
    if (id !== undefined) this.lastId = id;
    const event = new MessageEvent<string>(type, {
      data: text,
      lastEventId: this.lastId,
    });
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }

  /** The connection drops, or the server answered with an error status. */
  fail(): void {
    this.readyState = 0;
    const event = new MessageEvent<string>("error");
    for (const listener of this.listeners.get("error") ?? []) listener(event);
  }
}

/** A factory for `LiveEvents` that keeps every source it made, newest last. */
export function fakeSources(): {
  sources: FakeEventSource[];
  create: (url: string) => FakeEventSource;
  latest: () => FakeEventSource;
} {
  const sources: FakeEventSource[] = [];
  return {
    sources,
    create: (url) => {
      const source = new FakeEventSource(url);
      sources.push(source);
      return source;
    },
    latest: () => {
      const source = sources.at(-1);
      if (source === undefined) throw new Error("no event source was opened");
      return source;
    },
  };
}
