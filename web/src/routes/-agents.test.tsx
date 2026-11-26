import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { monitoringKeys } from "@/api/monitoring";
import { ALL_PERMISSIONS, DEV_USER, FakeApi, fetchHandler } from "@/test/fake-api";
import { problem, renderApp } from "@/test/render";

function seed() {
  const fake = new FakeApi();
  fake.addAgent("probe-eu-1", "eu-west-1", { assigned: 42, secondsAgo: 3, clockOffsetMs: 12 });
  fake.addAgent("probe-us-1", "us-east-1", { assigned: 38, secondsAgo: 1, clockOffsetMs: -1_850 });
  fake.addAgent("probe-eu-old", "eu-west-1", {
    live: false,
    assigned: 0,
    secondsAgo: 3_600,
    clockOffsetMs: null,
  });
  return fake;
}

function row(name: string): HTMLElement {
  const header = screen.getByRole("rowheader", { name: new RegExp(`^${name}`) });
  const found = header.closest("tr");
  if (found === null) throw new Error(`no row for ${name}`);
  return found;
}

describe("settings: agents", () => {
  it("lists each agent's region, liveness, last poll, load and clock offset", async () => {
    renderApp(fetchHandler(seed()), "/settings/agents");
    await screen.findByRole("table", { name: "Agents" });

    expect(screen.getByRole("link", { name: "Agents" })).toHaveAttribute("aria-current", "page");
    const eu = row("probe-eu-1");
    expect(eu).toHaveTextContent("eu-west-1");
    expect(eu).toHaveTextContent("Live");
    expect(eu).toHaveTextContent("3.0 s ago");
    expect(eu).toHaveTextContent("42");
    expect(eu).toHaveTextContent("12 ms ahead");
    expect(row("probe-us-1")).toHaveTextContent("1.9 s behind, large");
    const old = row("probe-eu-old");
    expect(old).toHaveTextContent("Not seen lately");
    expect(old).toHaveTextContent("60 min ago");
    expect(old).toHaveTextContent("Not measured");
  });

  it("filters by liveness through the address", async () => {
    const fake = seed();
    const { router } = renderApp(fetchHandler(fake), "/settings/agents");
    await screen.findByRole("table", { name: "Agents" });
    const show = screen.getByRole("group", { name: "Show agents" });

    await userEvent.click(within(show).getByRole("button", { name: "Not live" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ live: false }));
    await waitFor(() =>
      expect(screen.queryByRole("rowheader", { name: /^probe-eu-1/ })).toBeNull(),
    );
    expect(row("probe-eu-old")).toBeInTheDocument();
    const sent = fake.requests.filter((r) => r.url.includes("/agents")).at(-1);
    expect(new URL(sent?.url ?? "").searchParams.get("live")).toBe("false");

    await userEvent.click(within(show).getByRole("button", { name: "Live" }));
    await waitFor(() => expect(router.state.location.search).toEqual({ live: true }));
    await waitFor(() => expect(row("probe-us-1")).toBeInTheDocument());
    expect(within(show).getByRole("button", { name: "Live" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
  });

  it("pages through many agents", async () => {
    const fake = seed();
    fake.pageSize = 2;
    renderApp(fetchHandler(fake), "/settings/agents");
    const table = await screen.findByRole("table", { name: "Agents" });
    expect(within(table).getAllByRole("rowheader")).toHaveLength(2);
    expect(screen.getByText("Showing 2 agents, more to load")).toBeInTheDocument();
    // The next page is read later, on a server clock 15 s on: its "ago" counts from its own read.
    fake.heartbeat();
    await userEvent.click(screen.getByRole("button", { name: "Show more" }));
    await waitFor(() => expect(within(table).getAllByRole("rowheader")).toHaveLength(3));
    expect(row("probe-eu-old")).toHaveTextContent("60 min 15 s ago");
    expect(row("probe-eu-1")).toHaveTextContent("3.0 s ago");
  });

  it("keeps showing the agents when reading them again fails, and says when they were read", async () => {
    const fake = seed();
    const answer = fetchHandler(fake);
    let failing = false;
    const { queryClient } = renderApp(async (request) => {
      if (failing && new URL(request.url).pathname === "/api/v1/agents") {
        return problem(503, "unavailable", "the database is failing over");
      }
      return answer(request);
    }, "/settings/agents");
    await screen.findByRole("table", { name: "Agents" });
    expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument();

    // The 15 s read fails (a failover, a network drop) while an agent may be dying.
    failing = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.agents });
    expect(
      await screen.findByText(
        /^The agents could not be read again: the database is failing over\. The list is as read at \d/,
      ),
    ).toBeVisible();
    // Nothing is taken away: the rows stay, with what the last read said of them.
    expect(row("probe-eu-1")).toHaveTextContent("3.0 s ago");
    expect(screen.queryByText("Could not load the agents")).not.toBeInTheDocument();

    failing = false;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.agents });
    await waitFor(() =>
      expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument(),
    );
  });

  it("dims each agent's liveness while the list is the last read's, and says as of when", async () => {
    const fake = seed();
    const answer = fetchHandler(fake);
    let failing = false;
    const { queryClient } = renderApp(async (request) => {
      if (failing && new URL(request.url).pathname === "/api/v1/agents") {
        return problem(503, "unavailable", "the database is failing over");
      }
      return answer(request);
    }, "/settings/agents");
    await screen.findByRole("table", { name: "Agents" });
    expect(document.querySelector("[data-not-live]")).toBeNull();

    failing = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.agents });
    // On every row, in words, as a stream's status says it: a wall zoomed past the sentence
    // above the table still reads Live as the last read's.
    await waitFor(() => expect(row("probe-eu-1")).toHaveTextContent(/Liveas of \d/));
    expect(within(row("probe-eu-1")).getByText("Live").closest("[data-not-live]")).not.toBeNull();
    expect(row("probe-eu-old")).toHaveTextContent(/Not seen latelyas of \d/);

    failing = false;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.agents });
    await waitFor(() => expect(document.querySelector("[data-not-live]")).toBeNull());
    expect(row("probe-eu-1")).not.toHaveTextContent(/as of/);
  });

  it("is not offered without agents:read, and says why when opened anyway", async () => {
    const fake = seed();
    fake.me = { ...DEV_USER, permissions: ALL_PERMISSIONS.filter((p) => p !== "agents:read") };
    renderApp(fetchHandler(fake), "/settings/agents");
    expect(
      await screen.findByText(
        "Viewing agents needs the agents:read permission. Ask an administrator for it.",
      ),
    ).toBeInTheDocument();
    // A refusal is not an outage: nothing to retry.
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
    const nav = screen.getByRole("navigation", { name: "Settings" });
    await waitFor(() =>
      expect(within(nav).queryByRole("link", { name: "Agents" })).not.toBeInTheDocument(),
    );
    expect(within(nav).getByRole("link", { name: "Auth profiles" })).toBeInTheDocument();
  });
});
