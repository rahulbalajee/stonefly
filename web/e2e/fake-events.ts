/**
 * The live event stream in the browser tests: an `EventSource` the test plays the server for.
 *
 * Playwright cannot hold a routed response open, so an event stream through `page.route` would
 * end after its first events. Instead the page gets this stand-in before any of its scripts
 * run (`page.addInitScript`). Every stream opens with `ready` like the server's (with an id on a
 * fresh stream, none on a resumed one), and the test sends the rest through `emit`.
 *
 * `ready`'s `live_from` is the fake API's clock (`window.__stoneflyServerTime`, exposed by the
 * fixtures), never the page's: the page compares it with heartbeats from that same clock, and
 * the page's clock is whatever date the test runs on.
 */

import type { Page } from "@playwright/test";
import type { FakeEvent } from "../src/test/fake-api";

interface PageEvents {
  emit(type: string, data: unknown, id?: string): boolean;
  drop(): boolean;
  urls(): string[];
}

declare global {
  interface Window {
    __stoneflyEvents: PageEvents;
    /** The fake API's clock, from the test side; absent when the test exposes none. */
    __stoneflyServerTime?: () => Promise<string>;
  }
}

/** Runs in the page: no imports, no outer variables. */
export function installFakeEventSource(): void {
  type Listener = (event: MessageEvent<string>) => void;
  const sources: PageEventSource[] = [];

  class PageEventSource {
    static readonly CONNECTING = 0;
    static readonly OPEN = 1;
    static readonly CLOSED = 2;
    readyState = 0;
    readonly url: string;
    readonly withCredentials = false;
    private lastId = "";
    private readonly listeners = new Map<string, Set<Listener>>();

    constructor(url: string | URL) {
      this.url = new URL(String(url), window.location.href).href;
      sources.push(this);
      const resumed = new URL(this.url).searchParams.has("last_event_id");
      const id = resumed ? undefined : `ready-${sources.length}`;
      window.setTimeout(async () => {
        const liveFrom = (await window.__stoneflyServerTime?.()) ?? new Date().toISOString();
        this.dispatch("ready", { live_from: liveFrom, replayed: 0 }, id);
      }, 0);
    }

    addEventListener(type: string, listener: Listener): void {
      const set = this.listeners.get(type) ?? new Set<Listener>();
      set.add(listener);
      this.listeners.set(type, set);
    }

    removeEventListener(type: string, listener: Listener): void {
      this.listeners.get(type)?.delete(listener);
    }

    close(): void {
      this.readyState = 2;
    }

    dispatch(type: string, data: unknown, id?: string): boolean {
      if (this.readyState === 2) return false;
      this.readyState = 1;
      if (id !== undefined) this.lastId = id;
      const event = new MessageEvent<string>(type, {
        data: JSON.stringify(data),
        lastEventId: this.lastId,
      });
      for (const listener of this.listeners.get(type) ?? []) listener(event);
      return true;
    }

    fail(): boolean {
      if (this.readyState === 2) return false;
      this.readyState = 0;
      for (const listener of this.listeners.get("error") ?? []) listener(new MessageEvent("error"));
      return true;
    }
  }

  const open = () => sources.filter((s) => s.readyState !== 2).at(-1);
  Object.defineProperty(window, "EventSource", { value: PageEventSource, configurable: true });
  window.__stoneflyEvents = {
    emit: (type, data, id) => open()?.dispatch(type, data, id) ?? false,
    drop: () => open()?.fail() ?? false,
    urls: () => sources.map((s) => s.url),
  };
}

/** The test's side of the stream. */
export function liveEvents(page: Page) {
  return {
    /** Sends an event on the page's open stream; fails when no stream is open. */
    async send(event: FakeEvent): Promise<void> {
      const sent = await page.evaluate(
        ([type, data, id]) => window.__stoneflyEvents.emit(type, data, id ?? undefined),
        [event.type, event.data, event.id ?? null] as const,
      );
      if (!sent) throw new Error(`no open event stream for ${event.type}`);
    },
    /** Every stream the page opened, as URLs, oldest first. */
    urls: () => page.evaluate(() => window.__stoneflyEvents.urls()),
  };
}
