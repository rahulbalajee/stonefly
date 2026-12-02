import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { json, problem, renderApp } from "@/test/render";
import { blockLocalStorage } from "@/test/storage";

const DEV_USER = {
  id: "01a207a3-912c-7465-9a1a-5b414ab296ea",
  tenant_id: "01a207a3-9111-7373-ae2c-b307d8157b77",
  email: "dev@stonefly.local",
  display_name: "Developer",
  role: "admin",
  permissions: ["view_monitoring", "manage_monitoring", "manage_alerting", "administer"],
  created_at: "2026-11-23T09:01:29.772254Z",
};

/** The signed-in user, and an empty list for every page that asks for one. */
function shellApi(request: Request): Response {
  const path = new URL(request.url).pathname;
  if (path === "/api/v1/me") return json(DEV_USER);
  if (path === "/api/v1/status") {
    return json({
      as_of: "2027-01-15T08:00:00Z",
      counts: { up: 0, degraded: 0, down: 0, unknown: 0 },
      strip_start: "2027-01-15T07:01:00Z",
      strip_provisional_from: "2027-01-15T07:56:00Z",
      items: [],
      next_cursor: null,
    });
  }
  return json({ items: [], next_cursor: null });
}

describe("app shell", () => {
  it("shows the signed-in user from GET /api/v1/me", async () => {
    const { requests } = renderApp(shellApi);

    expect(await screen.findByTestId("user-name")).toHaveTextContent("Developer");
    expect(screen.getByText("Admin")).toBeInTheDocument();
    // The header and every permission check share one cached request.
    await screen.findByRole("heading", { name: "Overview" });
    expect(requests.filter((r) => new URL(r.url).pathname === "/api/v1/me")).toHaveLength(1);
  });

  it("marks the current page in the navigation", async () => {
    renderApp(shellApi);
    const nav = await screen.findByRole("navigation", { name: "Main" });
    expect(within(nav).getByRole("link", { name: "Overview" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    expect(within(nav).getByRole("link", { name: "Settings" })).not.toHaveAttribute("aria-current");
  });

  it("marks the Settings section as current on every settings page", async () => {
    renderApp(shellApi, "/settings/auth-profiles");
    const nav = await screen.findByRole("navigation", { name: "Main" });
    await waitFor(() =>
      expect(within(nav).getByRole("link", { name: "Settings" })).toHaveAttribute(
        "aria-current",
        "true",
      ),
    );
  });

  it("lists the sections that exist today, in order", async () => {
    renderApp(shellApi);
    const nav = await screen.findByRole("navigation", { name: "Main" });
    expect(
      within(nav)
        .getAllByRole("link")
        .map((link) => link.textContent),
    ).toEqual(["Overview", "Streams", "Settings"]);
    // There is no list page of streams yet: the section opens the overview's list of them.
    expect(within(nav).getByRole("link", { name: "Streams" })).toHaveAttribute("href", "/#streams");
    expect(within(nav).getByRole("link", { name: "Streams" })).not.toHaveAttribute("aria-current");
  });

  it("marks the Streams section as current on a stream's pages, and the overview not", async () => {
    renderApp(shellApi, "/streams/new");
    await screen.findByRole("heading", { name: "Add stream", level: 1 });
    const nav = screen.getByRole("navigation", { name: "Main" });
    expect(within(nav).getByRole("link", { name: "Streams" })).toHaveAttribute(
      "aria-current",
      "true",
    );
    expect(within(nav).getByRole("link", { name: "Overview" })).not.toHaveAttribute("aria-current");
  });

  it("marks one entry current at a time: the overview, once Streams opens its list", async () => {
    const { router } = renderApp(shellApi);
    const nav = await screen.findByRole("navigation", { name: "Main" });
    await userEvent.click(within(nav).getByRole("link", { name: "Streams" }));
    await waitFor(() => expect(router.state.location.hash).toBe("streams"));
    // The list is a part of the overview, so the overview is still the page the reader is on.
    const current = within(nav)
      .getAllByRole("link")
      .filter((link) => link.hasAttribute("aria-current"))
      .map((link) => [link.textContent, link.getAttribute("aria-current")]);
    expect(current).toEqual([["Overview", "page"]]);
  });

  it("keeps the navigation and the live state in one header, and the page in main", async () => {
    renderApp(shellApi);
    const nav = await screen.findByRole("navigation", { name: "Main" });
    const header = screen.getByRole("banner");
    expect(header).toContainElement(nav);
    expect(header).toContainElement(screen.getByRole("button", { name: "Display settings" }));
    expect(screen.getByRole("main")).toContainElement(
      screen.getByRole("heading", { name: "Overview", level: 1 }),
    );
    expect(screen.getByRole("link", { name: "Skip to content" })).toHaveAttribute("href", "#main");
  });

  it("explains a server outage with the detail and the request id", async () => {
    renderApp(() => problem(503, "unavailable", "a dependency is unavailable", "req-42"));

    const alert = await screen.findByText("Could not load your account");
    const panel = alert.closest("[role=alert]");
    expect(panel).not.toBeNull();
    const scoped = within(panel as HTMLElement);
    expect(scoped.getByText("a dependency is unavailable")).toBeInTheDocument();
    expect(scoped.getByText("Request id req-42")).toBeInTheDocument();
    expect(scoped.getByRole("button", { name: "Retry" })).toBeInTheDocument();
  });

  it("does not retry a client error", async () => {
    const { requests } = renderApp(() =>
      problem(401, "unauthenticated", "authentication required"),
    );

    await screen.findByText("Could not load your account");
    await screen.findByText("Could not load the streams");
    const paths = requests.map((r) => new URL(r.url).pathname);
    expect(paths.filter((p) => p === "/api/v1/me")).toHaveLength(1);
    // Once for the list and once for the streams that need attention.
    expect(paths.filter((p) => p === "/api/v1/status")).toHaveLength(2);
  });

  it("mounts and applies display settings when browser storage is blocked", async () => {
    const restore = blockLocalStorage();
    try {
      renderApp(shellApi);
      expect(await screen.findByTestId("user-name")).toHaveTextContent("Developer");

      const user = userEvent.setup();
      await user.click(screen.getByRole("button", { name: "Display settings" }));
      await user.click(await screen.findByRole("menuitemradio", { name: "Dark" }));
      expect(document.documentElement).toHaveClass("dark");
    } finally {
      restore();
    }
  });

  it("shows a not-found page for an unknown address", async () => {
    renderApp(shellApi, "/no/such/page");
    expect(await screen.findByRole("heading", { name: "Page not found" })).toBeInTheDocument();
  });
});
