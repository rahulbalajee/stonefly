import { screen, within } from "@testing-library/react";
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

describe("app shell", () => {
  it("shows the signed-in user from GET /api/v1/me", async () => {
    const { requests } = renderApp(() => json(DEV_USER));

    expect(await screen.findByTestId("user-name")).toHaveTextContent("Developer");
    expect(screen.getByText("Admin")).toBeInTheDocument();
    expect(
      await screen.findByRole("heading", { name: "Signed in as Developer" }),
    ).toBeInTheDocument();
    const permissions = screen.getByRole("list", { name: "Your permissions" });
    expect(within(permissions).getAllByRole("listitem")).toHaveLength(4);
    // Both components share one cached request.
    expect(requests.map((r) => new URL(r.url).pathname)).toEqual(["/api/v1/me"]);
  });

  it("marks the current page in the navigation", async () => {
    renderApp(() => json(DEV_USER));
    const nav = await screen.findByRole("navigation", { name: "Main" });
    expect(within(nav).getByRole("link", { name: "Overview" })).toHaveAttribute(
      "aria-current",
      "page",
    );
  });

  it("explains a server outage with the detail and the request id", async () => {
    renderApp(() => problem(503, "unavailable", "a dependency is unavailable", "req-42"));

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Could not load your account");
    expect(alert).toHaveTextContent("a dependency is unavailable");
    expect(alert).toHaveTextContent("Request id req-42");
    expect(within(alert).getByRole("button", { name: "Retry" })).toBeInTheDocument();
  });

  it("does not retry a client error", async () => {
    const { requests } = renderApp(() =>
      problem(401, "unauthenticated", "authentication required"),
    );

    await screen.findByRole("alert");
    expect(requests).toHaveLength(1);
  });

  it("mounts and applies display settings when browser storage is blocked", async () => {
    const restore = blockLocalStorage();
    try {
      renderApp(() => json(DEV_USER));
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
    renderApp(() => json(DEV_USER), "/no/such/page");
    expect(await screen.findByRole("heading", { name: "Page not found" })).toBeInTheDocument();
  });
});
