import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { ALL_PERMISSIONS, DEV_USER, FakeApi, fetchHandler } from "@/test/fake-api";
import { renderApp } from "@/test/render";
import { pageHolds } from "@/test/secrets";

const LIVE_URL = "https://cdn.example.com/live/master.m3u8";
/** A signed URL's token, typed by the operator; the server stores and returns it redacted. */
const QUERY_SECRET = "synthetic-query-secret-5e1d";
/** The fake moves a test one step per read, a second apart: three reads to a result. */
const RESULT_WITHIN = { timeout: 5_000 };

async function openForm(fake: FakeApi) {
  const user = userEvent.setup();
  renderApp(fetchHandler(fake), "/streams/new");
  const first = await screen.findByRole("group", { name: "Endpoint 1" });
  return { user, first };
}

describe("testing an endpoint before saving", () => {
  it("asks an agent to read the URL and shows the ladder it found, with nothing saved", async () => {
    const fake = new FakeApi();
    const { user, first } = await openForm(fake);
    const test = await within(first).findByRole("button", { name: "Test this URL" });
    expect(test).toBeDisabled();
    expect(test).toHaveAccessibleDescription("Enter the URL to test it.");

    await user.type(within(first).getByRole("textbox", { name: /^URL/ }), LIVE_URL);
    await user.click(test);

    const status = within(first).getByRole("status");
    await waitFor(
      () => expect(status).toHaveTextContent("An agent is reading the URL."),
      RESULT_WITHIN,
    );
    await waitFor(
      () => expect(status).toHaveTextContent("Test passed: a live ladder of 3 renditions."),
      RESULT_WITHIN,
    );
    const ladder = within(first).getByRole("table", { name: "Ladder" });
    expect(
      within(ladder)
        .getAllByRole("rowheader")
        .map((r) => r.textContent),
    ).toEqual(["1080p/index.m3u8", "720p/index.m3u8", "360p/index.m3u8"]);
    expect(within(ladder).getAllByRole("row")[1]).toHaveTextContent("6.0 Mbit/s1920x1080");
    expect(within(first).getByText("Live")).toBeInTheDocument();
    expect(within(first).getByText("4.0 s")).toBeInTheDocument();
    expect(within(first).getByText("Yes: live-edge lag can be measured")).toBeInTheDocument();
    expect(within(first).getByText("None", { selector: "dd" })).toBeInTheDocument();
    expect(
      within(first).getByText("Line 7: EXT-X-PROGRAM-DATE-TIME jumps back 0.2 s between segments"),
    ).toBeInTheDocument();
    const timings = within(first).getByRole("table", { name: "Timings" });
    expect(within(timings).getAllByRole("row")).toHaveLength(5);
    expect(within(first).getByRole("button", { name: "Test this URL" })).toBeEnabled();

    const start = fake.requests.find((r) => r.method === "POST");
    expect(start?.body).toEqual({
      source: { kind: "static", url: LIVE_URL },
      auth_profile_id: null,
    });
    expect(fake.channels.size).toBe(0);
  });

  it("sends the auth profile chosen, and says when the URL changed since the test", async () => {
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("Example CDN token", ["*.example.com"]);
    const { user, first } = await openForm(fake);
    await user.type(within(first).getByRole("textbox", { name: /^URL/ }), LIVE_URL);
    await user.selectOptions(
      within(first).getByRole("combobox", { name: "Auth profile" }),
      profile.name,
    );
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    await waitFor(
      () => expect(within(first).getByRole("status")).toHaveTextContent("Test passed"),
      RESULT_WITHIN,
    );
    expect(fake.requests.find((r) => r.method === "POST")?.body).toMatchObject({
      auth_profile_id: profile.id,
    });

    await user.type(within(first).getByRole("textbox", { name: /^URL/ }), "?b=2");
    expect(within(first).getByRole("status")).toHaveTextContent(
      "The URL or auth profile changed since the last test. Test again.",
    );
  });

  it("stops saying the test passed once the URL or auth profile is edited", async () => {
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("Example CDN token", ["*.example.com"]);
    const { user, first } = await openForm(fake);
    const url = within(first).getByRole("textbox", { name: /^URL/ });
    await user.type(url, LIVE_URL);
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    const status = within(first).getByRole("status");
    await waitFor(() => expect(status).toHaveTextContent("Test passed"), RESULT_WITHIN);

    // Another URL, maybe a broken one: the pass was the old URL's.
    await user.type(url, "?b=2");
    expect(status).not.toHaveTextContent(/passed/);
    expect(status).toHaveTextContent(
      "The URL or auth profile changed since the last test. Test again.",
    );
    // Nor is what the old URL turned out to be shown as this one's.
    expect(within(first).queryByRole("table", { name: "Ladder" })).not.toBeInTheDocument();

    // Back to the URL tested, the result is its own again.
    await user.clear(url);
    await user.type(url, LIVE_URL);
    expect(status).toHaveTextContent("Test passed: a live ladder of 3 renditions.");
    expect(within(first).getByRole("table", { name: "Ladder" })).toBeInTheDocument();

    // Another auth profile is another test too.
    await user.selectOptions(
      within(first).getByRole("combobox", { name: "Auth profile" }),
      profile.name,
    );
    expect(status).not.toHaveTextContent(/passed/);
    expect(status).toHaveTextContent("changed since the last test");
  });

  it("keeps a result with the URL it tested when the URL is edited while the test starts", {
    timeout: 10_000,
  }, async () => {
    const fake = new FakeApi();
    const answer = fetchHandler(fake);
    // Holds the request that starts the test, so the operator can type while it is out.
    let release = () => {};
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const user = userEvent.setup();
    renderApp(async (request) => {
      if (request.method === "POST" && new URL(request.url).pathname === "/api/v1/probe-tests") {
        await held;
      }
      return answer(request);
    }, "/streams/new");
    const first = await screen.findByRole("group", { name: "Endpoint 1" });
    const url = within(first).getByRole("textbox", { name: /^URL/ });
    await user.type(url, LIVE_URL);
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    const status = within(first).getByRole("status");
    expect(status).toHaveTextContent("Starting the test.");

    // URL A was sent; the operator corrects it to URL B before the answer comes back.
    await user.type(url, "?b=2");
    release();
    await waitFor(
      () =>
        expect(status).toHaveTextContent(
          "The URL or auth profile changed since the last test. Test again.",
        ),
      RESULT_WITHIN,
    );
    expect(status).not.toHaveTextContent(/passed/);
    expect(within(first).queryByRole("table", { name: "Ladder" })).not.toBeInTheDocument();

    // The one test started was of URL A, and the reads followed that test, by its id.
    const posts = fake.requests.filter((r) => r.method === "POST");
    expect(posts).toHaveLength(1);
    expect(posts[0]?.body).toMatchObject({ source: { url: LIVE_URL } });
    const [started] = [...fake.probeTests.keys()];
    const reads = fake.requests.filter(
      (r) => r.method === "GET" && r.url.includes("/probe-tests/"),
    );
    expect(reads.length).toBeGreaterThan(0);
    expect(reads.map((r) => new URL(r.url).pathname)).toEqual(
      reads.map(() => `/api/v1/probe-tests/${started}`),
    );

    // Back to URL A, the pass is shown as its own.
    await user.clear(url);
    await user.type(url, LIVE_URL);
    expect(status).toHaveTextContent("Test passed: a live ladder of 3 renditions.");
    expect(within(first).getByRole("table", { name: "Ladder" })).toBeInTheDocument();
  });

  it("shows why the agent could not read the URL", async () => {
    const fake = new FakeApi();
    const { user, first } = await openForm(fake);
    await user.type(
      within(first).getByRole("textbox", { name: /^URL/ }),
      "https://cdn.example.com/missing/master.m3u8",
    );
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    await waitFor(
      () =>
        expect(within(first).getByRole("status")).toHaveTextContent(
          "Test failed: the origin answered 404 Not Found.",
        ),
      RESULT_WITHIN,
    );
    expect(within(first).getByText("The test could not read the URL.")).toBeInTheDocument();
    expect(within(first).getByText(/\(HTTP 404\)/)).toBeInTheDocument();
  });

  it("shows a secret typed into the URL nowhere but the field, only the requests as stored", async () => {
    const fake = new FakeApi();
    const { user, first } = await openForm(fake);
    const field = within(first).getByRole("textbox", { name: /^URL/ });
    await user.type(field, `${LIVE_URL}?token=${QUERY_SECRET}`);
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    await waitFor(
      () => expect(within(first).getByRole("status")).toHaveTextContent("Test passed"),
      RESULT_WITHIN,
    );
    // The console holds the secret (the field, and the test it started), so this can fail on
    // what the console itself draws, not only on what the server sends back.
    expect(field).toHaveValue(`${LIVE_URL}?token=${QUERY_SECRET}`);
    expect(fake.requests.find((r) => r.method === "POST")?.body).toMatchObject({
      source: { url: `${LIVE_URL}?token=${QUERY_SECRET}` },
    });
    const timings = within(first).getByRole("table", { name: "Timings" });
    expect(within(timings).getAllByText(/token=REDACTED/).length).toBeGreaterThan(0);
    expect(pageHolds(QUERY_SECRET, field)).toBe(false);
  });

  it("says when no agent picked the test up", async () => {
    const fake = new FakeApi();
    fake.probeTestOutcome = () => "expire";
    const { user, first } = await openForm(fake);
    await user.type(within(first).getByRole("textbox", { name: /^URL/ }), LIVE_URL);
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    await waitFor(
      () =>
        expect(within(first).getByRole("status")).toHaveTextContent(
          "No agent ran the test within 30 seconds.",
        ),
      RESULT_WITHIN,
    );
  });

  it("explains a refusal: too many tests at once, or a host the profile does not allow", async () => {
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("Other CDN token", ["*.example.net"]);
    fake.openProbeTestLimit = 0;
    const { user, first } = await openForm(fake);
    await user.type(within(first).getByRole("textbox", { name: /^URL/ }), LIVE_URL);
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    expect(await within(first).findByRole("alert")).toHaveTextContent(
      "Ten tests are already waiting or running for your team.",
    );

    fake.openProbeTestLimit = 10;
    await user.selectOptions(
      within(first).getByRole("combobox", { name: "Auth profile" }),
      profile.name,
    );
    await user.click(within(first).getByRole("button", { name: "Test this URL" }));
    await waitFor(() =>
      expect(within(first).getByRole("alert")).toHaveTextContent(
        "The test was refused: the URL's host is not one of the auth profile's allowed_hosts",
      ),
    );
  });

  it("keeps each endpoint's test with its own group", async () => {
    const fake = new FakeApi();
    const { user, first } = await openForm(fake);
    await user.type(within(first).getByRole("textbox", { name: /^URL/ }), LIVE_URL);
    await user.click(screen.getByRole("button", { name: "Add endpoint" }));
    const second = screen.getByRole("group", { name: "Endpoint 2" });
    await user.type(within(second).getByRole("textbox", { name: /^URL/ }), LIVE_URL);
    await user.click(within(second).getByRole("button", { name: "Test this URL" }));
    await waitFor(
      () => expect(within(second).getByRole("status")).toHaveTextContent("Test passed"),
      RESULT_WITHIN,
    );
    expect(within(first).queryByRole("table", { name: "Ladder" })).not.toBeInTheDocument();
    expect(within(first).getByRole("status")).toBeEmptyDOMElement();
  });

  it("offers no Test button without permission to run probe tests", async () => {
    const fake = new FakeApi();
    fake.me = { ...DEV_USER, permissions: ALL_PERMISSIONS.filter((p) => p !== "probe_tests:run") };
    const { first } = await openForm(fake);
    await screen.findByRole("textbox", { name: "Stream name" });
    // The auth profiles are read only once the user's permissions are known.
    await waitFor(() =>
      expect(fake.requests.some((r) => r.url.includes("/auth-profiles"))).toBe(true),
    );
    expect(within(first).queryByRole("button", { name: "Test this URL" })).not.toBeInTheDocument();
  });
});
