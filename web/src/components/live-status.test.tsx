import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { LiveSnapshot } from "@/api/events";
import { LiveBanner, LiveIndicator } from "./live-status";

const OPEN: LiveSnapshot = {
  connection: "open",
  following: true,
  stale: false,
  lastLiveAt: Date.parse("2027-01-15T08:00:00Z"),
  asOf: Date.parse("2027-01-15T08:00:00Z"),
  liveAsOf: "2027-01-15T08:00:00Z",
  resyncPending: false,
  resyncOverdue: false,
  silent: false,
  lastClosedReason: undefined,
};

describe("the live status", () => {
  it("says nothing while the stream is live", () => {
    render(
      <>
        <LiveIndicator live={OPEN} />
        <LiveBanner live={OPEN} />
      </>,
    );
    expect(screen.getByText("Live")).toBeInTheDocument();
    expect(screen.getByRole("status")).toBeEmptyDOMElement();
  });

  it("warns that what is shown may be out of date once the stream is stale", () => {
    const live = { ...OPEN, connection: "reconnecting" as const, stale: true };
    render(
      <>
        <LiveIndicator live={live} />
        <LiveBanner live={live} />
      </>,
    );
    expect(screen.getByText("Not live")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Live updates have stopped");
    expect(screen.getByRole("status")).toHaveTextContent(/last confirmed live at/);
    expect(screen.getByRole("status")).toHaveTextContent("Trying to reconnect.");
  });

  it("tells a server that stopped hearing changes from a lost connection", () => {
    render(<LiveBanner live={{ ...OPEN, stale: true }} />);
    expect(screen.getByRole("status")).toHaveTextContent(
      "The server has not heard new changes for a while.",
    );
  });

  it("says the connection may be lost when nothing at all arrives", () => {
    render(<LiveBanner live={{ ...OPEN, stale: true, silent: true }} />);
    const banner = screen.getByRole("status");
    expect(banner).toHaveTextContent(
      "Nothing has arrived from the server for a while, not even a heartbeat, so the connection may be lost. Reconnecting.",
    );
    expect(banner).not.toHaveTextContent("has not heard new changes");
  });

  it("says when it reloads after missed updates", () => {
    render(<LiveBanner live={{ ...OPEN, resyncPending: true }} />);
    expect(screen.getByRole("status")).toHaveTextContent(
      "Some live updates were missed; reloading.",
    );
  });

  it("says it is reloading, never live, while a resync is pending", () => {
    const live = { ...OPEN, resyncPending: true };
    render(
      <>
        <LiveIndicator live={live} />
        <LiveBanner live={live} />
      </>,
    );
    expect(screen.getByText("Reloading")).toBeInTheDocument();
    expect(screen.queryByText("Live")).not.toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent(
      "Some live updates were missed; reloading.",
    );
  });

  it("warns in full once a pending resync is overdue", () => {
    const live = { ...OPEN, resyncPending: true, resyncOverdue: true };
    render(
      <>
        <LiveIndicator live={live} />
        <LiveBanner live={live} />
      </>,
    );
    expect(screen.getByText("Not live")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent("Live updates are incomplete");
    expect(screen.getByRole("status")).toHaveTextContent(
      "Some updates were missed and reloading has not worked yet",
    );
  });

  it("shows nothing when the page does not follow the stream", () => {
    const idle = { ...OPEN, connection: "idle" as const, stale: true };
    const { container } = render(<LiveIndicator live={idle} />);
    expect(container).toBeEmptyDOMElement();
  });
});
