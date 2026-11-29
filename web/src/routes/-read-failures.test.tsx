import { onlineManager } from "@tanstack/react-query";
import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import { monitoringKeys } from "@/api/monitoring";
import { examplePoll, FakeApi, fetchHandler } from "@/test/fake-api";
import { problem, renderApp } from "@/test/render";

/**
 * The console's answers to reads that fail after a good one (PR 2.8, from the #17 review):
 * what was shown stays, said to be the last read's; a page that cannot be added says so with a
 * retry; an offline browser fails its reads instead of pausing them without a word.
 */

const DOWN = "the database is failing over";

function seed() {
  const fake = new FakeApi();
  const profile = fake.addAuthProfile("Example CDN token", ["*.example.net"], {
    kind: "static",
    headers: { "x-cdn-token": "synthetic-secret-value-1234" },
  });
  const { channel, endpoints } = fake.addChannel("Example Sports 1", {}, [
    {
      name: "cdn-b",
      url: "https://cdn.example.net/live/master.m3u8",
      auth_profile_id: profile.id,
    },
  ]);
  const [cdnB] = endpoints;
  if (cdnB === undefined) throw new Error();
  fake.setStatus(cdnB.id, "up", "all checks pass");
  return { fake, profile, channel, cdnB };
}

/**
 * Renders the app over `fake`, failing with a 503 every request `fails` picks while
 * `failing.on` is set.
 */
function renderFailing(fake: FakeApi, path: string, fails: (url: URL, method: string) => boolean) {
  const answer = fetchHandler(fake);
  const failing = { on: false };
  const rendered = renderApp(async (request) => {
    if (failing.on && fails(new URL(request.url), request.method)) {
      return problem(503, "unavailable", DOWN);
    }
    return answer(request);
  }, path);
  return { ...rendered, failing };
}

afterEach(() => {
  onlineManager.setOnline(true);
});

describe("a failed re-read keeps what was shown", () => {
  it("on a stream's page: its name, labels and endpoints stay, said to be the last read's", async () => {
    const { fake, channel } = seed();
    const { queryClient, failing } = renderFailing(
      fake,
      `/streams/${channel.id}`,
      (url, method) =>
        method === "GET" &&
        (url.pathname === `/api/v1/channels/${channel.id}` ||
          (url.pathname === "/api/v1/endpoints" && url.searchParams.has("channel_id"))),
    );
    const table = await screen.findByRole("table", { name: "Endpoints" });

    failing.on = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.channel(channel.id) });
    await queryClient.invalidateQueries({
      queryKey: monitoringKeys.channelEndpoints(channel.id),
    });
    expect(
      await screen.findByText(
        new RegExp(
          `^This stream could not be read again: ${DOWN}\\. Its name and labels are as read at \\d`,
        ),
      ),
    ).toBeVisible();
    expect(
      await screen.findByText(
        new RegExp(
          `^The endpoints could not be read again: ${DOWN}\\. The table is as read at \\d`,
        ),
      ),
    ).toBeVisible();
    expect(screen.queryByText("Could not load this stream")).not.toBeInTheDocument();
    expect(screen.queryByText("Could not load the endpoints")).not.toBeInTheDocument();
    expect(screen.getByRole("heading", { level: 1, name: "Example Sports 1" })).toBeVisible();
    expect(within(table).getByRole("row", { name: /cdn-b/ })).toBeInTheDocument();

    failing.on = false;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.channel(channel.id) });
    await queryClient.invalidateQueries({
      queryKey: monitoringKeys.channelEndpoints(channel.id),
    });
    await waitFor(() =>
      expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument(),
    );
  });

  it("on the timeline: the bar stays, said to be the last read's", async () => {
    const { fake, channel, cdnB } = seed();
    const { queryClient, failing } = renderFailing(fake, `/streams/${channel.id}`, (url) =>
      url.pathname.endsWith("/timeline"),
    );
    const history = await screen.findByRole("region", { name: "History" });
    await within(history).findByRole("img");

    failing.on = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.timeline(cdnB.id, "poll") });
    expect(
      await within(history).findByText(
        new RegExp(`^The timeline could not be read again: ${DOWN}\\. The bar is as read at \\d`),
      ),
    ).toBeVisible();
    expect(within(history).queryByText("Could not load the timeline")).not.toBeInTheDocument();
    expect(within(history).getByRole("img")).toBeInTheDocument();
  });

  it("on the history lists: the status changes stay, said to be the last read's", async () => {
    const { fake, channel, cdnB } = seed();
    const { queryClient, failing } = renderFailing(fake, `/streams/${channel.id}`, (url) =>
      url.pathname.endsWith("/status-changes"),
    );
    const changes = await screen.findByRole("list", { name: /Status changes of cdn-b/ });

    failing.on = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusChanges(cdnB.id) });
    expect(
      await screen.findByText(
        new RegExp(
          `^The status changes could not be read again: ${DOWN}\\. The changes below are as read at \\d`,
        ),
      ),
    ).toBeVisible();
    expect(within(changes).getAllByRole("listitem")).toHaveLength(1);
  });

  it("on an auth profile: the form keeps what is typed, and its users stay", async () => {
    const { fake, profile } = seed();
    const { queryClient, failing } = renderFailing(
      fake,
      `/settings/auth-profiles/${profile.id}`,
      (url, method) =>
        method === "GET" &&
        (url.pathname === `/api/v1/auth-profiles/${profile.id}` ||
          (url.pathname === "/api/v1/endpoints" && url.searchParams.has("auth_profile_id"))),
    );
    const name = await screen.findByRole("textbox", { name: /^Name/ });
    await screen.findByRole("link", { name: "cdn-b" });
    await userEvent.clear(name);
    await userEvent.type(name, "Renamed token");

    failing.on = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.authProfile(profile.id) });
    await queryClient.invalidateQueries({
      queryKey: monitoringKeys.profileEndpoints(profile.id),
    });
    expect(
      await screen.findByText(
        new RegExp(
          `^This auth profile could not be read again: ${DOWN}\\. The profile below is as read at \\d`,
        ),
      ),
    ).toBeVisible();
    expect(
      await screen.findByText(
        new RegExp(
          `^The endpoints using it could not be read again: ${DOWN}\\. The list is as read at \\d`,
        ),
      ),
    ).toBeVisible();
    expect(screen.queryByText("Could not load this auth profile")).not.toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: /^Name/ })).toHaveValue("Renamed token");
    expect(screen.getByRole("link", { name: "cdn-b" })).toBeInTheDocument();
  });

  it("on a stream's edit page: the form keeps what is typed", async () => {
    const { fake, channel } = seed();
    const { queryClient, failing } = renderFailing(
      fake,
      `/streams/${channel.id}/edit`,
      (url, method) => method === "GET" && url.pathname === `/api/v1/channels/${channel.id}`,
    );
    const name = await screen.findByRole("textbox", { name: /^Stream name/ });
    await userEvent.type(name, " HD");

    failing.on = true;
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.channel(channel.id) });
    await waitFor(() =>
      expect(queryClient.getQueryState(monitoringKeys.channel(channel.id))?.status).toBe("error"),
    );
    expect(screen.queryByText("Could not load this stream")).not.toBeInTheDocument();
    expect(screen.getByRole("textbox", { name: /^Stream name/ })).toHaveValue(
      "Example Sports 1 HD",
    );
  });
});

describe("auth profile choices in the stream forms", () => {
  for (const page of ["new", "edit"] as const) {
    it(`keep the last read's choices on the ${page} page when reading them again fails, with a retry`, async () => {
      const { fake, channel } = seed();
      const { queryClient, failing } = renderFailing(
        fake,
        page === "new" ? "/streams/new" : `/streams/${channel.id}/edit`,
        (url, method) => method === "GET" && url.pathname === "/api/v1/auth-profiles",
      );
      const choice = await screen.findByRole("combobox", { name: /^Auth profile/ });
      await within(choice).findByRole("option", { name: "Example CDN token" });

      failing.on = true;
      await queryClient.invalidateQueries({ queryKey: monitoringKeys.authProfileAll });
      expect(
        await screen.findByText(
          new RegExp(
            `^The auth profiles could not be read again: ${DOWN}\\. The choices are as read at \\d`,
          ),
        ),
      ).toBeVisible();
      expect(
        within(screen.getByRole("combobox", { name: /^Auth profile/ })).getByRole("option", {
          name: "Example CDN token",
        }),
      ).toBeInTheDocument();

      failing.on = false;
      await userEvent.click(screen.getByRole("button", { name: "Read the auth profiles again" }));
      await waitFor(() =>
        expect(screen.queryByText(/could not be read again/)).not.toBeInTheDocument(),
      );
    });
  }

  it("say so with a retry when the first read fails", async () => {
    const { fake } = seed();
    const answer = fetchHandler(fake);
    let failing = true;
    renderApp(async (request) => {
      if (failing && new URL(request.url).pathname === "/api/v1/auth-profiles") {
        return problem(503, "unavailable", DOWN);
      }
      return answer(request);
    }, "/streams/new");
    expect(await screen.findByText("Could not load the auth profiles")).toBeVisible();

    failing = false;
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    const choice = await screen.findByRole("combobox", { name: /^Auth profile/ });
    expect(
      await within(choice).findByRole("option", { name: "Example CDN token" }),
    ).toBeInTheDocument();
    expect(screen.queryByText("Could not load the auth profiles")).not.toBeInTheDocument();
  });
});

describe("a page that cannot be added says so, with a retry", () => {
  it("on the auth profiles list", async () => {
    const fake = new FakeApi();
    fake.addAuthProfile("First token", ["a.example.net"]);
    fake.addAuthProfile("Second token", ["b.example.net"]);
    fake.pageSize = 1;
    const { failing } = renderFailing(fake, "/settings/auth-profiles", (url) =>
      url.searchParams.has("cursor"),
    );
    await screen.findByRole("link", { name: "First token" });

    failing.on = true;
    await userEvent.click(screen.getByRole("button", { name: "Show more" }));
    expect(await screen.findByText("Could not load more auth profiles")).toBeVisible();
    expect(screen.getByRole("link", { name: "First token" })).toBeInTheDocument();

    failing.on = false;
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByRole("link", { name: "Second token" })).toBeInTheDocument();
    expect(screen.queryByText("Could not load more auth profiles")).not.toBeInTheDocument();
  });

  it("on the agents page", async () => {
    const fake = new FakeApi();
    fake.addAgent("probe-eu-1", "eu-west-1", { assigned: 1, secondsAgo: 1, clockOffsetMs: 0 });
    fake.addAgent("probe-us-1", "us-east-1", { assigned: 1, secondsAgo: 1, clockOffsetMs: 0 });
    fake.pageSize = 1;
    const { failing } = renderFailing(fake, "/settings/agents", (url) =>
      url.searchParams.has("cursor"),
    );
    const table = await screen.findByRole("table", { name: "Agents" });

    failing.on = true;
    await userEvent.click(screen.getByRole("button", { name: "Show more" }));
    expect(await screen.findByText("Could not load more agents")).toBeVisible();

    failing.on = false;
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(within(table).getAllByRole("rowheader")).toHaveLength(2));
    expect(screen.queryByText("Could not load more agents")).not.toBeInTheDocument();
  });

  it("on the history lists", async () => {
    const { fake, channel, cdnB } = seed();
    fake.pageSize = 1;
    fake.polls.set(cdnB.id, [
      examplePoll("2027-01-15T07:59:20Z", "up"),
      examplePoll("2027-01-15T07:59:40Z", "up"),
    ]);
    const { failing } = renderFailing(
      fake,
      `/streams/${channel.id}`,
      (url) => url.pathname.endsWith("/polls") && url.searchParams.has("cursor"),
    );
    const rounds = await screen.findByRole("table", { name: "Reload rounds, newest first" });

    failing.on = true;
    await userEvent.click(screen.getByRole("button", { name: "Show older rounds" }));
    expect(await screen.findByText("Could not load older rounds")).toBeVisible();
    expect(within(rounds).getAllByRole("row")).toHaveLength(2);

    failing.on = false;
    await userEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(within(rounds).getAllByRole("row")).toHaveLength(3));
    expect(screen.queryByText("Could not load older rounds")).not.toBeInTheDocument();
  });
});

describe("an offline browser", () => {
  /** What `fetch` does with no network: it rejects, no response at all. */
  function offline(fake: FakeApi, path: string, unreachable: (url: URL) => boolean) {
    const answer = fetchHandler(fake);
    const network = { down: false };
    const rendered = renderApp(async (request) => {
      if (network.down && unreachable(new URL(request.url))) {
        throw new TypeError("Failed to fetch");
      }
      return answer(request);
    }, path);
    return { ...rendered, network };
  }

  it("fails a stream's status reads instead of pausing them, and says so", async () => {
    const { fake, channel } = seed();
    const { queryClient, network } = offline(
      fake,
      `/streams/${channel.id}`,
      (url) => url.pathname === `/api/v1/channels/${channel.id}/status`,
    );
    await screen.findByRole("region", { name: "Status" });

    network.down = true;
    onlineManager.setOnline(false);
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.channelStatus(channel.id) });
    expect(
      await screen.findByText(
        /^This stream's status could not be read again: Failed to fetch\. The checks below are as read at \d/,
      ),
    ).toBeVisible();
  });

  it("fails the overview's reads instead of pausing them, and says so", async () => {
    const { fake } = seed();
    const { queryClient, network } = offline(fake, "/", (url) => url.pathname === "/api/v1/status");
    await screen.findByRole("table", { name: /Streams/ });

    network.down = true;
    onlineManager.setOnline(false);
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.statusOverviews });
    expect(
      await screen.findByText(/^The streams could not be read again: Failed to fetch\./),
    ).toBeVisible();
  });

  it("fails the agents' reads instead of pausing them, and says so", async () => {
    const fake = new FakeApi();
    fake.addAgent("probe-eu-1", "eu-west-1", { assigned: 1, secondsAgo: 1, clockOffsetMs: 0 });
    const { queryClient, network } = offline(
      fake,
      "/settings/agents",
      (url) => url.pathname === "/api/v1/agents",
    );
    await screen.findByRole("table", { name: "Agents" });

    network.down = true;
    onlineManager.setOnline(false);
    await queryClient.invalidateQueries({ queryKey: monitoringKeys.agentList("") });
    expect(
      await screen.findByText(/^The agents could not be read again: Failed to fetch\./),
    ).toBeVisible();
  });
});
