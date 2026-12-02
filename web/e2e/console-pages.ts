import type { Page } from "@playwright/test";
import type { Check, Status } from "../src/api/client";
import { type Preferences, STORAGE_KEY, type TextSize } from "../src/lib/preferences";
import { examplePoll, exampleSample, FAKE_EPOCH, type FakeApi } from "../src/test/fake-api";
import { expect } from "./fixtures";

/**
 * Every page of the console with data on it, for the checks that walk them all (axe, the
 * keyboard). The fleet holds each status, advisories on two endpoints of one stream, agents
 * and auth profiles. Synthetic data only: example.com and example.net hosts, invented names.
 */
export function seedFleet(api: FakeApi) {
  const token = api.addAuthProfile("Example CDN token", ["*.example.net"], {
    kind: "static",
    headers: { "x-cdn-token": "synthetic-secret-value-1234" },
  });
  api.addAuthProfile("Example origin key", ["origin.example.com"], {
    kind: "static",
    bearer_token: "synthetic-seed-token",
  });
  const { channel, endpoints } = api.addChannel(
    "Example Sports 1",
    { tier: "premium", league: "example-football" },
    [
      { name: "primary", url: "https://origin.example.com/live/sports1/master.m3u8" },
      {
        name: "cdn-b",
        url: "https://cdn.example.net/live/sports1/master.m3u8",
        auth_profile_id: token.id,
      },
    ],
  );
  const [primary, cdnB] = endpoints;
  if (primary === undefined || cdnB === undefined) throw new Error("no endpoint");
  api.setStatus(primary.id, "up", "all checks pass", {
    lagMs: 8_200,
    speedRatio: 0.31,
    strip: strip([["up", 60]]),
    checks: [
      check("playlist_stalled", "ok", "down", "newest segment 4 s old"),
      advisory("timestamps_ahead", "the newest segment ends 8.1 s ahead of the clock"),
    ],
  });
  api.setStatus(cdnB.id, "down", "playlist_stalled: no new segment for 24 s", {
    strip: strip([
      ["up", 52],
      ["degraded", 3],
      ["down", 5],
    ]),
    checks: [
      check("playlist_stalled", "fail", "down", "no new segment for 24 s", "720p/index.m3u8"),
      check("segment_slow", "ok", "degraded", "downloads take 0.31x their duration"),
      advisory("window_short", "the playlist lists 30 s, under 3 target durations (36 s)"),
    ],
  });
  api.polls.set(cdnB.id, [
    examplePoll("2027-01-15T07:59:56Z", "down", true),
    examplePoll("2027-01-15T07:59:52Z", "down", true),
    examplePoll("2027-01-15T07:59:48Z", "degraded"),
  ]);
  api.samples.set(cdnB.id, [exampleSample("2027-01-15T07:59:30Z", 18_451)]);

  const fleet: [string, Status, string, [Status | null, number][], number][] = [
    [
      "Example News 24",
      "degraded",
      "segment_slow: downloads take 1.3x their duration",
      [
        ["up", 40],
        ["degraded", 20],
      ],
      1,
    ],
    [
      "Example Movies East",
      "up",
      "all checks pass",
      [
        ["up", 30],
        ["down", 2],
        ["up", 28],
      ],
      2,
    ],
    [
      "Example Weather",
      "unknown",
      "no read for 45 s",
      [
        ["up", 55],
        ["unknown", 5],
      ],
      0,
    ],
    ["Example Kids", "up", "all checks pass", [["up", 60]], 0],
  ];
  for (const [name, status, reason, pattern, advisories] of fleet) {
    const slug = name.toLowerCase().replace(/[^a-z0-9]+/g, "-");
    const made = api.addChannel(name, {}, [
      { name: "primary", url: `https://origin.example.com/live/${slug}/master.m3u8` },
    ]);
    const endpoint = made.endpoints[0];
    if (endpoint === undefined) throw new Error("no endpoint");
    api.setStatus(endpoint.id, status, reason, {
      strip: strip(pattern),
      checks: Array.from({ length: advisories }, (_, i) =>
        advisory(i === 0 ? "timestamps_ahead" : "cadence_irregular", "an example advisory"),
      ),
    });
  }
  api.addAgent("probe-eu-1", "eu-west-1", { assigned: 42 });
  api.addAgent("probe-us-1", "us-east-1", { assigned: 38, clockOffsetMs: -1_850 });
  api.addAgent("probe-eu-old", "eu-west-1", { live: false, secondsAgo: 3_600 });
  return { channel, cdnB, token };
}

type Seeded = ReturnType<typeof seedFleet>;

/** A page: its name in test titles, its address, and what shows that its reads answered. */
export interface ConsolePage {
  name: string;
  path: (seeded: Seeded) => string;
  ready: (page: Page) => Promise<void>;
}

export const CONSOLE_PAGES: readonly ConsolePage[] = [
  {
    name: "overview",
    path: () => "/",
    ready: async (page) => {
      await expect(page.getByRole("region", { name: "Needs attention" })).toContainText(
        "Example Sports 1",
      );
      await expect(page.getByRole("table", { name: "Streams", exact: true })).toContainText(
        "Example Kids",
      );
    },
  },
  {
    name: "stream",
    path: (s) => `/streams/${s.channel.id}?endpoint=${s.cdnB.id}`,
    ready: async (page) => {
      await expect(page.getByRole("region", { name: "Endpoint cdn-b", exact: true })).toContainText(
        "Window short",
      );
      await expect(page.getByRole("table", { name: "Endpoints" })).toBeVisible();
      await expect(page.getByRole("table", { name: "Reload rounds, newest first" })).toBeVisible();
    },
  },
  {
    name: "add stream",
    path: () => "/streams/new",
    ready: async (page) =>
      expect(page.getByRole("combobox", { name: "Probe profile" })).toHaveValue(/.+/),
  },
  {
    name: "edit stream",
    path: (s) => `/streams/${s.channel.id}/edit`,
    ready: async (page) =>
      expect(page.getByRole("textbox", { name: "Stream name" })).toHaveValue("Example Sports 1"),
  },
  {
    name: "agents",
    path: () => "/settings/agents",
    ready: async (page) =>
      expect(page.getByRole("table", { name: "Agents" }).getByRole("rowheader")).toHaveCount(3),
  },
  {
    name: "auth profiles",
    path: () => "/settings/auth-profiles",
    ready: async (page) =>
      expect(page.getByRole("table", { name: "Auth profiles" }).getByRole("link")).toHaveCount(2),
  },
  {
    name: "auth profile",
    path: (s) => `/settings/auth-profiles/${s.token.id}`,
    ready: async (page) =>
      expect(page.getByRole("region", { name: "Used by" }).getByRole("link")).toHaveText("cdn-b"),
  },
  {
    name: "add auth profile",
    path: () => "/settings/auth-profiles/new",
    ready: async (page) => expect(page.getByRole("textbox", { name: /^Name/ })).toBeVisible(),
  },
];

/** The text sizes the checks run at: the default (16 px) and the largest (20 px). */
export const TEXT_SIZES = ["default", "larger"] as const satisfies readonly TextSize[];

/** The root font size each of those sizes must give. */
const ROOT_FONT_SIZE: Record<(typeof TEXT_SIZES)[number], string> = {
  default: "16px",
  larger: "20px",
};

/**
 * Opens a page in a theme and text size, as a stored preference applies them before the first
 * paint, and waits until every read on it has answered: its own sign, then no placeholder
 * left anywhere. Then checks the theme and size took: a stored preference the app does not read
 * (another key, a value it no longer parses) falls back to light at 16 px without a word, and
 * every check on the page would measure the wrong thing.
 */
export async function openPage(
  page: Page,
  api: FakeApi,
  target: ConsolePage,
  theme: "light" | "dark",
  textSize: (typeof TEXT_SIZES)[number],
) {
  const stored: Preferences = { theme, textSize };
  await page.addInitScript(([key, value]) => window.localStorage.setItem(key, value), [
    STORAGE_KEY,
    JSON.stringify(stored),
  ] as const);
  await page.clock.install({ time: FAKE_EPOCH });
  const response = await page.goto(target.path(seedFleet(api)));
  await target.ready(page);
  await expect(page.locator(".animate-pulse")).toHaveCount(0);
  const root = page.locator("html");
  if (theme === "dark") {
    await expect(root, "the stored dark theme is applied").toHaveClass(/(^|\s)dark(\s|$)/);
  } else {
    await expect(root, "the stored light theme is applied").not.toHaveClass(/(^|\s)dark(\s|$)/);
  }
  await expect(root, `the stored ${textSize} text size is applied`).toHaveCSS(
    "font-size",
    ROOT_FONT_SIZE[textSize],
  );
  return response;
}

function check(
  kind: string,
  level: Check["level"],
  severity: Check["severity"],
  summary: string,
  rendition: string | null = null,
): Check {
  return { kind, level, severity, summary, rendition, since: "2027-01-15T07:40:00Z" };
}

function advisory(kind: string, summary: string): Check {
  return check(kind, "warn", "advisory", summary);
}

/** A status strip of 60 cells from runs of one status, oldest first, padded with no data. */
function strip(runs: [Status | null, number][]): (Status | null)[] {
  const cells = runs.flatMap(([status, n]) => new Array<Status | null>(n).fill(status));
  return [...new Array<Status | null>(Math.max(0, 60 - cells.length)).fill(null), ...cells].slice(
    -60,
  );
}
