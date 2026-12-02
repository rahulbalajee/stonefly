import { render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { Check, EndpointCurrentStatus } from "@/api/client";
import { FakeApi, fetchHandler } from "@/test/fake-api";
import { renderApp } from "@/test/render";
import { AdvisoryCount, EndpointHealth } from "./stream-status";

const AT = "2027-01-15T07:59:00Z";

function check(
  kind: string,
  level: Check["level"],
  severity: Check["severity"],
  summary: string,
  rendition: string | null = null,
): Check {
  return { kind, level, severity, summary, rendition, since: AT };
}

function endpoint(checks: Check[]): EndpointCurrentStatus {
  return {
    id: "0000000e-0000-4000-8000-000000000002",
    channel_id: "0000000c-0000-4000-8000-000000000001",
    name: "primary",
    enabled: true,
    status: "degraded",
    reason: "cadence_irregular: segment durations spread 2.1 s around 6 s",
    since: AT,
    version: 4,
    last_observation_at: AT,
    stale_after: null,
    live_edge_lag_ms: 9_400,
    speed_ratio: 0.32,
    checks,
    assignment: { agent_id: null, unassigned_reason: "no live agent can probe it" },
  };
}

/** The rows of a table by their header cell: the check's name, then its rendition. */
function rowNames(table: HTMLElement): string[] {
  return within(table)
    .getAllByRole("rowheader")
    .map((cell) => cell.textContent ?? "");
}

describe("an endpoint's advisories", () => {
  it("are listed apart from the checks that make the status, in a hue of their own", () => {
    render(
      <EndpointHealth
        endpoint={endpoint([
          check("manifest_unreachable", "ok", "down", "every playlist answered"),
          check("playlist_stalled", "ok", "down", "newest segment 4 s old"),
          check("cadence_irregular", "warn", "degraded", "segment durations spread 2.1 s"),
          check(
            "timestamps_ahead",
            "warn",
            "advisory",
            "the newest segment ends 8.1 s ahead of the clock",
          ),
          check("latency_high", "unknown", "advisory", "the playlist stands still"),
          check(
            "window_short",
            "fail",
            "advisory",
            "the playlist lists 30 s, under 3 target durations (36 s)",
            "video/720p.m3u8",
          ),
        ])}
      />,
    );

    // The checks keep what bears on the status, an advisory kind that has nothing to say
    // included, in the server's order.
    const checks = screen.getByRole("table", { name: "Checks of endpoint primary" });
    expect(rowNames(checks)).toEqual([
      "Manifest unreachable",
      "Playlist stalled",
      "Cadence irregular",
      "Latency high",
    ]);

    const section = screen.getByRole("region", { name: "Advisories Endpoint primary" });
    expect(section).toHaveTextContent("They never change the status and never notify.");
    const advisories = within(section).getByRole("table", {
      name: "Advisories of endpoint primary",
    });
    expect(rowNames(advisories)).toEqual(["Timestamps ahead", "Window shortvideo/720p.m3u8"]);
    const short = within(advisories).getByRole("row", { name: /Window short/ });
    expect(short).toHaveTextContent("the playlist lists 30 s, under 3 target durations (36 s)");
    expect(short).toHaveTextContent("video/720p.m3u8");
    // Never a status's colour or word: an advisory is not a warning of the stream.
    expect(section.querySelector("[class*='status-']")).toBeNull();
    expect(section).not.toHaveTextContent(/Warning|Failing/);
    expect(section.querySelectorAll(".text-advisory")).toHaveLength(3);
  });

  it("are named after their own heading and their endpoint's, so two endpoints' differ", () => {
    const advisory = check("timestamps_ahead", "warn", "advisory", "ends 8.1 s ahead of the clock");
    render(
      <>
        <EndpointHealth endpoint={endpoint([advisory])} />
        <EndpointHealth
          endpoint={{
            ...endpoint([advisory]),
            id: "0000000e-0000-4000-8000-000000000003",
            name: "cdn-b",
          }}
        />
      </>,
    );
    // A landmark's name must tell it from the others on the page: two regions both named
    // "Advisories" read the same in a screen reader's landmark list.
    const sections = screen.getAllByRole("region", { name: /Advisories/ });
    expect(sections).toHaveLength(2);
    expect(screen.getByRole("region", { name: "Advisories Endpoint primary" })).toBe(sections[0]);
    expect(screen.getByRole("region", { name: "Advisories Endpoint cdn-b" })).toBe(sections[1]);
  });

  it("leave no section when none stands", () => {
    render(
      <EndpointHealth
        endpoint={endpoint([
          check("playlist_stalled", "ok", "down", "newest segment 4 s old"),
          check("timestamps_ahead", "ok", "advisory", "the newest segment ends on the clock"),
        ])}
      />,
    );
    expect(screen.queryByRole("region", { name: /Advisories/ })).toBeNull();
    const checks = screen.getByRole("table", { name: "Checks of endpoint primary" });
    expect(rowNames(checks)).toEqual(["Playlist stalled", "Timestamps ahead"]);
  });

  it("are counted on a row as a marker that says how many, and nothing when there are none", () => {
    const { container, rerender } = render(<AdvisoryCount count={0} />);
    expect(container).toBeEmptyDOMElement();
    rerender(<AdvisoryCount count={1} />);
    expect(container).toHaveTextContent(/^1 advisory$/);
    rerender(<AdvisoryCount count={3} />);
    expect(container).toHaveTextContent(/^3 advisories$/);
    expect(container.querySelector("[class*='status-']")).toBeNull();
  });

  it("reach the stream's page with its reads", async () => {
    const fake = new FakeApi();
    const { channel, endpoints } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
    ]);
    const [primary] = endpoints;
    if (primary === undefined) throw new Error();
    fake.setStatus(primary.id, "up", "all checks pass", {
      checks: [
        check("playlist_stalled", "ok", "down", "newest segment 4 s old"),
        check(
          "target_duration_inflated",
          "warn",
          "advisory",
          "target duration 12 s is 2.0x the longest segment (6 s)",
        ),
      ],
    });
    renderApp(fetchHandler(fake), `/streams/${channel.id}`);

    const health = await screen.findByRole("region", { name: "Endpoint primary" });
    const section = await within(health).findByRole("region", {
      name: "Advisories Endpoint primary",
    });
    expect(section).toHaveTextContent("Target duration inflated");
    expect(section).toHaveTextContent("target duration 12 s is 2.0x the longest segment (6 s)");
    // The status stays what the checks make it.
    expect(screen.getByRole("region", { name: "Status" })).toHaveTextContent("Up");
  });
});
