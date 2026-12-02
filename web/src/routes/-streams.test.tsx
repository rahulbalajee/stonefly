import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import type { Endpoint } from "@/api/client";
import { temporaryEndpointName } from "@/lib/stream-draft";
import { FakeApi, FULL_PROFILE_ID, fetchHandler, STANDARD_PROFILE_ID } from "@/test/fake-api";
import { renderApp } from "@/test/render";

function render(fake: FakeApi, path: string) {
  return renderApp(fetchHandler(fake), path);
}

/**
 * The fake behind a network that can hold the answers to one kind of request, to catch what the
 * page offers while a read is still on its way.
 */
function holdingNetwork(fake: FakeApi) {
  const answer = fetchHandler(fake);
  let gate: { method: string; path: string; open: Promise<void> } | undefined;
  return {
    handler: async (request: Request) => {
      const held =
        gate !== undefined &&
        request.method === gate.method &&
        new URL(request.url).pathname === gate.path;
      if (held) await gate?.open;
      return answer(request);
    },
    /** Holds every `method` request to `path` until the returned function is called. */
    hold(method: string, path: string): () => void {
      let release = () => {};
      const open = new Promise<void>((resolve) => {
        release = resolve;
      });
      gate = { method, path, open };
      return () => {
        gate = undefined;
        release();
      };
    },
  };
}

function sent(fake: FakeApi, method: string, path: string) {
  return fake.requests.filter(
    (r) => r.method === method && new URL(r.url, "http://x").pathname === path,
  );
}

describe("the overview's stream list", () => {
  it("lists streams a page at a time", async () => {
    const fake = new FakeApi();
    fake.pageSize = 2;
    fake.addChannel("Example Sports 1", { tier: "premium" });
    fake.addChannel("Example Sports 2", { tier: "standard" });
    fake.addChannel("Example News", { tier: "premium" });
    render(fake, "/");

    const table = await screen.findByRole("table", { name: "Streams" });
    expect(
      within(table)
        .getAllByRole("link")
        .map((l) => l.textContent),
    ).toEqual(["Example Sports 1", "Example Sports 2"]);
    expect(screen.getByText("Showing 2 streams, more to load")).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "Show more" }));
    await waitFor(() => expect(within(table).getAllByRole("link")).toHaveLength(3));
    expect(screen.getByText("Showing 3 streams")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Show more" })).not.toBeInTheDocument();
  });

  it("filters by a label selector kept in the address", async () => {
    const fake = new FakeApi();
    fake.addChannel("Example Sports 1", { tier: "premium" });
    fake.addChannel("Example Sports 2", { tier: "standard" });
    const { router } = render(fake, "/");

    await screen.findByRole("table", { name: "Streams" });
    await userEvent.type(screen.getByRole("textbox", { name: "Filter by labels" }), "tier=premium");
    await userEvent.click(screen.getByRole("button", { name: "Filter" }));

    await waitFor(() => expect(router.state.location.search).toEqual({ labels: "tier=premium" }));
    const table = await screen.findByRole("table", { name: "Streams" });
    await waitFor(() =>
      expect(
        within(table)
          .getAllByRole("link")
          .map((l) => l.textContent),
      ).toEqual(["Example Sports 1"]),
    );
    const last = sent(fake, "GET", "/api/v1/status").at(-1);
    expect(new URL(last?.url ?? "", "http://x").searchParams.get("labels")).toBe("tier=premium");
  });

  it("shows a refused selector at the filter field, not as an outage", async () => {
    const fake = new FakeApi();
    render(fake, "/?labels=tier");

    const field = await screen.findByRole("textbox", { name: "Filter by labels" });
    await waitFor(() => expect(field).toHaveAttribute("aria-invalid", "true"));
    expect(field).toHaveAccessibleDescription(/every selector term must be key=value/);
    expect(screen.queryByText("Could not load the streams")).not.toBeInTheDocument();
    // Nor in the section pinned above the list, which reads with the same selector.
    expect(screen.queryByText(/Could not load the streams that need attention/)).toBeNull();
    expect(screen.queryByRole("region", { name: /Needs attention/ })).toBeNull();
  });

  it("invites adding the first stream", async () => {
    render(new FakeApi(), "/");
    expect(await screen.findByText("No streams are monitored yet")).toBeInTheDocument();
    expect(screen.getAllByRole("link", { name: "Add stream" }).length).toBeGreaterThan(0);
  });
});

describe("adding a stream", () => {
  it("creates the stream and both endpoints in one request, then opens it", async () => {
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("CDN token", ["*.example.net"]);
    const user = userEvent.setup();
    const { router } = render(fake, "/streams/new");

    await user.type(
      await screen.findByRole("textbox", { name: "Stream name" }),
      "Example Sports 1",
    );
    await user.click(screen.getByRole("button", { name: "Add label" }));
    await user.type(screen.getByRole("textbox", { name: "Label 1 key" }), "tier");
    await user.type(screen.getByRole("textbox", { name: "Label 1 value" }), "premium");

    const first = screen.getByRole("group", { name: "Endpoint 1" });
    expect(within(first).getByRole("textbox", { name: "Name" })).toHaveValue("primary");
    await user.type(
      within(first).getByRole("textbox", { name: /^URL/ }),
      "https://origin.example.com/live/master.m3u8",
    );
    // The standard profile is preselected once the profiles load.
    await waitFor(() =>
      expect(within(first).getByRole("combobox", { name: "Probe profile" })).toHaveValue(
        STANDARD_PROFILE_ID,
      ),
    );

    await user.click(screen.getByRole("button", { name: "Add endpoint" }));
    const second = screen.getByRole("group", { name: "Endpoint 2" });
    await waitFor(() =>
      expect(within(second).getByRole("textbox", { name: "Name" })).toHaveFocus(),
    );
    await user.type(within(second).getByRole("textbox", { name: "Name" }), "cdn-b");
    await user.type(
      within(second).getByRole("textbox", { name: /^URL/ }),
      "https://cdn.example.net/live/master.m3u8",
    );
    await user.selectOptions(
      within(second).getByRole("combobox", { name: "Auth profile" }),
      "CDN token",
    );
    await user.selectOptions(
      within(second).getByRole("combobox", { name: "Probe profile" }),
      "Full",
    );

    await user.click(screen.getByRole("button", { name: "Add stream" }));

    await screen.findByRole("heading", { level: 1, name: "Example Sports 1" });
    const [create] = sent(fake, "POST", "/api/v1/channels");
    expect(create?.body).toEqual({
      name: "Example Sports 1",
      labels: { tier: "premium" },
      endpoints: [
        {
          name: "primary",
          labels: {},
          source: { kind: "static", url: "https://origin.example.com/live/master.m3u8" },
          auth_profile_id: null,
          probe_profile_id: STANDARD_PROFILE_ID,
          enabled: true,
        },
        {
          name: "cdn-b",
          labels: {},
          source: { kind: "static", url: "https://cdn.example.net/live/master.m3u8" },
          auth_profile_id: profile.id,
          probe_profile_id: FULL_PROFILE_ID,
          enabled: true,
        },
      ],
    });
    const [channel] = [...fake.channels.values()];
    expect(router.state.location.pathname).toBe(`/streams/${channel?.id}`);
    const endpoints = await screen.findByRole("table", { name: "Endpoints" });
    expect(within(endpoints).getByRole("rowheader", { name: "primary" })).toBeInTheDocument();
    expect(within(endpoints).getByRole("rowheader", { name: "cdn-b" })).toBeInTheDocument();
    expect(within(endpoints).getByText("CDN token")).toBeInTheDocument();
  });

  it("offers every probe profile, the tenant's own on a later page of the list too", async () => {
    const fake = new FakeApi();
    fake.pageSize = 2;
    fake.addProbeProfile("Wall clock");
    render(fake, "/streams/new");

    const first = await screen.findByRole("group", { name: "Endpoint 1" });
    const select = within(first).getByRole("combobox", { name: "Probe profile" });
    await waitFor(() => expect(select).toHaveValue(STANDARD_PROFILE_ID));
    expect(
      within(select)
        .getAllByRole("option")
        .map((option) => option.textContent),
    ).toEqual(["Light", "Standard", "Full", "Wall clock"]);
    expect(sent(fake, "GET", "/api/v1/probe-profiles")).toHaveLength(2);
  });

  it("offers a probe profile created elsewhere when the form is opened again", async () => {
    const fake = new FakeApi();
    const { router } = render(fake, "/streams/new");
    const select = async () =>
      within(await screen.findByRole("group", { name: "Endpoint 1" })).getByRole("combobox", {
        name: "Probe profile",
      });
    await waitFor(async () => expect(await select()).toHaveValue(STANDARD_PROFILE_ID));

    // Tenants write probe profiles, so a list read an hour ago may lack one.
    fake.addProbeProfile("Wall clock");
    await router.navigate({ to: "/" });
    await screen.findByText("No streams are monitored yet");
    await router.navigate({ to: "/streams/new" });

    await waitFor(async () =>
      expect(
        within(await select()).getByRole("option", { name: "Wall clock" }),
      ).toBeInTheDocument(),
    );
  });

  it("asks for what is missing without calling the API", async () => {
    const fake = new FakeApi();
    const user = userEvent.setup();
    render(fake, "/streams/new");

    await user.click(await screen.findByRole("button", { name: "Add stream" }));

    const summary = await screen.findByRole("alert");
    expect(summary).toHaveFocus();
    expect(
      within(summary).getByRole("link", { name: "Stream name: Enter a name." }),
    ).toBeInTheDocument();
    expect(
      within(summary).getByRole("link", { name: "Endpoint 1 URL: Enter the playlist URL." }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("textbox", { name: "Stream name", description: /Enter a name/ }),
    ).toBeInvalid();
    expect(sent(fake, "POST", "/api/v1/channels")).toHaveLength(0);

    // Each entry of the summary takes the keyboard to its field.
    await user.click(within(summary).getByRole("link", { name: /Endpoint 1 URL/ }));
    expect(
      within(screen.getByRole("group", { name: "Endpoint 1" })).getByRole("textbox", {
        name: /^URL/,
      }),
    ).toHaveFocus();
  });

  it("puts each of the server's field errors on its field, endpoint 2's on endpoint 2", async () => {
    const fake = new FakeApi();
    fake.addChannel("Example Sports 1");
    const user = userEvent.setup();
    render(fake, "/streams/new");

    await user.type(await screen.findByRole("textbox", { name: "Stream name" }), "Example News");
    await user.click(screen.getByRole("button", { name: "Add label" }));
    await user.type(screen.getByRole("textbox", { name: "Label 1 key" }), "Tier");
    const first = screen.getByRole("group", { name: "Endpoint 1" });
    await user.type(
      within(first).getByRole("textbox", { name: /^URL/ }),
      "https://origin.example.com/live/master.m3u8",
    );
    await user.click(screen.getByRole("button", { name: "Add endpoint" }));
    const second = screen.getByRole("group", { name: "Endpoint 2" });
    await user.type(within(second).getByRole("textbox", { name: "Name" }), "cdn-b");
    await user.type(
      within(second).getByRole("textbox", { name: /^URL/ }),
      "https://viewer:secret@cdn.example.com/live/master.m3u8",
    );
    await user.click(screen.getByRole("button", { name: "Add stream" }));

    const summary = await screen.findByRole("alert");
    expect(summary).toHaveFocus();
    expect(summary).toHaveTextContent(
      "Endpoint 2 URL: must not carry a user name or password; put credentials in an auth profile",
    );
    expect(summary).toHaveTextContent(/Labels: label key "Tier"/);
    const badUrl = within(second).getByRole("textbox", { name: /^URL/ });
    expect(badUrl).toBeInvalid();
    expect(badUrl).toHaveAccessibleDescription(/must not carry a user name or password/);
    expect(within(first).getByRole("textbox", { name: /^URL/ })).toBeValid();
    expect(screen.getByRole("group", { name: "Labels" })).toHaveAccessibleDescription(
      /label key "Tier"/,
    );
    expect(fake.channels.size).toBe(1);
  });

  it("puts a taken name on the name field", async () => {
    const fake = new FakeApi();
    fake.addChannel("Example Sports 1");
    const user = userEvent.setup();
    render(fake, "/streams/new");

    await user.type(
      await screen.findByRole("textbox", { name: "Stream name" }),
      "example sports 1",
    );
    await user.type(
      within(screen.getByRole("group", { name: "Endpoint 1" })).getByRole("textbox", {
        name: /^URL/,
      }),
      "https://origin.example.com/a.m3u8",
    );
    await user.click(screen.getByRole("button", { name: "Add stream" }));

    await screen.findByRole("alert");
    expect(
      screen.getByRole("textbox", { name: "Stream name", description: /already exists/ }),
    ).toBeInvalid();
  });
});

describe("editing a stream", () => {
  function seeded() {
    const fake = new FakeApi();
    const { channel, endpoints } = fake.addChannel("Example Sports 1", { tier: "premium" }, [
      { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
      { name: "cdn-b", url: "https://cdn.example.com/live/master.m3u8" },
    ]);
    return { fake, channel, endpoints };
  }

  /** Types `names` into the name fields of endpoints 1, 2... in order. */
  async function renameEndpoints(user: ReturnType<typeof userEvent.setup>, names: string[]) {
    for (const [index, name] of names.entries()) {
      const group = await screen.findByRole("group", { name: `Endpoint ${index + 1}` });
      const field = within(group).getByRole("textbox", { name: "Name" });
      await user.clear(field);
      await user.type(field, name);
    }
  }

  it("shows an endpoint's own probe profile from a later page of the list as chosen", async () => {
    const fake = new FakeApi();
    fake.pageSize = 2;
    const own = fake.addProbeProfile("Wall clock", "full");
    const { channel, endpoints } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
    ]);
    const [endpoint] = endpoints;
    if (endpoint === undefined) throw new Error("seeded without an endpoint");
    fake.editEndpoint(endpoint.id, { probe_profile_id: own.id });
    render(fake, `/streams/${channel.id}/edit`);

    const first = await screen.findByRole("group", { name: "Endpoint 1" });
    const select = within(first).getByRole<HTMLSelectElement>("combobox", {
      name: "Probe profile",
    });
    await waitFor(() => expect(select.selectedOptions[0]?.textContent).toBe("Wall clock"));
    expect(select).toHaveValue(own.id);
  });

  it("swaps two endpoints' names in one save", async () => {
    const { fake, channel, endpoints } = seeded();
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}/edit`);

    await renameEndpoints(user, ["cdn-b", "primary"]);
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    const [first, second] = endpoints.map((e) => fake.endpoints.get(e.id));
    expect(first).toMatchObject({ name: "cdn-b", version: 3 });
    expect(second).toMatchObject({ name: "primary", version: 2 });
  });

  it("finishes a swap that stopped on the temporary name when saved again", async () => {
    const { fake, channel, endpoints } = seeded();
    const [first, second] = endpoints as [Endpoint, Endpoint];
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}/edit`);

    await renameEndpoints(user, ["cdn-b", "primary"]);
    fake.failNext("PATCH", new RegExp(`/endpoints/${second.id}$`), {
      status: 503,
      body: {
        type: "about:blank",
        title: "Service Unavailable",
        status: 503,
        code: "unavailable",
        detail: "the database is not answering",
      },
    });
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("the database is not answering");
    // The first endpoint already moved aside; a reload would show it under that name.
    expect(fake.endpoints.get(first.id)?.name).toBe(temporaryEndpointName(first.id));

    await user.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    expect(fake.endpoints.get(first.id)?.name).toBe("cdn-b");
    expect(fake.endpoints.get(second.id)?.name).toBe("primary");
  });

  it("sends only what changed, endpoint by endpoint, with the versions it read", async () => {
    const { fake, channel, endpoints } = seeded();
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}/edit`);

    const second = await screen.findByRole("group", { name: "Endpoint 2" });
    const url = within(second).getByRole("textbox", { name: /^URL/ });
    await user.clear(url);
    await user.type(url, "https://cdn2.example.com/live/master.m3u8");
    await user.click(within(second).getByRole("checkbox", { name: "Enabled" }));
    await user.click(screen.getByRole("button", { name: "Remove endpoint 1" }));
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    expect(sent(fake, "PATCH", `/api/v1/channels/${channel.id}`)).toHaveLength(0);
    const [removed] = sent(fake, "DELETE", `/api/v1/endpoints/${endpoints[0]?.id}`);
    expect(new URL(removed?.url ?? "", "http://x").searchParams.get("version")).toBe("1");
    expect(sent(fake, "PATCH", `/api/v1/endpoints/${endpoints[1]?.id}`)[0]?.body).toEqual({
      version: 1,
      source: { kind: "static", url: "https://cdn2.example.com/live/master.m3u8" },
      enabled: false,
    });
    expect(fake.endpoints.size).toBe(1);
  });

  it("shows a version conflict and saves the operator's edits over the latest version", async () => {
    const { fake, channel } = seeded();
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}/edit`);

    const name = await screen.findByRole("textbox", { name: "Stream name" });
    await user.clear(name);
    await user.type(name, "Example Sports One");
    // Someone else saves a label change meanwhile.
    fake.editChannel(channel.id, { labels: { tier: "premium", region: "eu" } });
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    const notice = await screen.findByRole("alert");
    expect(notice).toHaveTextContent("Someone else changed this while you were editing");
    expect(notice).toHaveFocus();
    expect(router.state.location.pathname).toBe(`/streams/${channel.id}/edit`);

    await user.click(within(notice).getByRole("button", { name: "Load theirs, keep my edits" }));
    const merged = await screen.findByRole("status", { name: "" });
    expect(merged).toHaveTextContent("Loaded the latest version with your edits on top.");
    expect(screen.getByRole("textbox", { name: "Stream name" })).toHaveValue("Example Sports One");
    expect(screen.getByRole("textbox", { name: "Label 2 key" })).toHaveValue("region");

    await user.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    expect(fake.channels.get(channel.id)).toMatchObject({
      name: "Example Sports One",
      labels: { tier: "premium", region: "eu" },
      version: 3,
    });
  });

  it("can drop the operator's edits instead and start from the latest version", async () => {
    const { fake, channel } = seeded();
    const user = userEvent.setup();
    render(fake, `/streams/${channel.id}/edit`);

    const name = await screen.findByRole("textbox", { name: "Stream name" });
    await user.clear(name);
    await user.type(name, "Mine");
    fake.editChannel(channel.id, { name: "Theirs" });
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    await user.click(await screen.findByRole("button", { name: "Load theirs, discard my edits" }));

    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Stream name" })).toHaveValue("Theirs"),
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("removes an endpoint someone else changed at their version, once the edits are merged", async () => {
    const { fake, channel, endpoints } = seeded();
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}/edit`);

    await user.click(await screen.findByRole("button", { name: "Remove endpoint 1" }));
    const kept = screen.getByRole("group", { name: "Endpoint 1" });
    const url = within(kept).getByRole("textbox", { name: /^URL/ });
    await user.clear(url);
    await user.type(url, "https://cdn2.example.com/live/master.m3u8");
    fake.editEndpoint(endpoints[0]?.id ?? "", { enabled: false });
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    const notice = await screen.findByRole("alert");
    await user.click(within(notice).getByRole("button", { name: "Load theirs, keep my edits" }));
    await screen.findByText("Loaded the latest version with your edits on top.");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    const versions = sent(fake, "DELETE", `/api/v1/endpoints/${endpoints[0]?.id}`).map((r) =>
      new URL(r.url, "http://x").searchParams.get("version"),
    );
    expect(versions).toEqual(["1", "2"]);
    expect([...fake.endpoints.values()].map((e) => [e.name, e.source.url])).toEqual([
      ["cdn-b", "https://cdn2.example.com/live/master.m3u8"],
    ]);
  });
});

describe("deleting a stream", () => {
  it("asks first, deletes with the version read, and returns to the overview", async () => {
    const fake = new FakeApi();
    const { channel } = fake.addChannel("Example Sports 1");
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}`);

    await user.click(await screen.findByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("alertdialog", { name: "Delete Example Sports 1?" });
    await user.click(within(dialog).getByRole("button", { name: "Delete stream" }));

    await waitFor(() => expect(router.state.location.pathname).toBe("/"));
    expect(fake.channels.size).toBe(0);
  });

  it("explains a version conflict in the dialog and deletes the latest version on request", async () => {
    const fake = new FakeApi();
    const { channel } = fake.addChannel("Example Sports 1");
    const user = userEvent.setup();
    const { router } = render(fake, `/streams/${channel.id}`);

    await user.click(await screen.findByRole("button", { name: "Delete" }));
    fake.editChannel(channel.id, { labels: { tier: "premium" } });
    const dialog = await screen.findByRole("alertdialog");
    await user.click(within(dialog).getByRole("button", { name: "Delete stream" }));

    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "Someone changed this stream after you opened it.",
    );
    const again = await within(dialog).findByRole("button", { name: "Delete anyway" });
    // The latest version loads behind the dialog before the second try.
    await waitFor(() => expect(screen.getByText("tier=premium")).toBeInTheDocument());
    await user.click(again);
    await waitFor(() => expect(router.state.location.pathname).toBe("/"));
    expect(fake.channels.size).toBe(0);
  });

  it("offers to delete anyway only once the latest version is read, and sends that version", async () => {
    const fake = new FakeApi();
    const { channel } = fake.addChannel("Example Sports 1");
    const network = holdingNetwork(fake);
    const user = userEvent.setup();
    const { router } = renderApp(network.handler, `/streams/${channel.id}`);

    await user.click(await screen.findByRole("button", { name: "Delete" }));
    fake.editChannel(channel.id, { labels: { tier: "premium" } });
    const release = network.hold("GET", `/api/v1/channels/${channel.id}`);
    const dialog = await screen.findByRole("alertdialog");
    await user.click(within(dialog).getByRole("button", { name: "Delete stream" }));

    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "Someone changed this stream after you opened it.",
    );
    // Confirming now would send the version that just conflicted.
    expect(within(dialog).queryByRole("button", { name: "Delete anyway" })).not.toBeInTheDocument();
    expect(
      within(dialog).getByRole("button", { name: "Loading the latest version" }),
    ).toBeDisabled();

    release();
    await user.click(await within(dialog).findByRole("button", { name: "Delete anyway" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/"));
    expect(fake.channels.size).toBe(0);
    const versions = sent(fake, "DELETE", `/api/v1/channels/${channel.id}`).map((r) =>
      new URL(r.url, "http://x").searchParams.get("version"),
    );
    expect(versions).toEqual(["1", "2"]);
  });
});
