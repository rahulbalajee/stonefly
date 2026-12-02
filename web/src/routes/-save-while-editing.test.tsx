import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { FakeApi, fetchHandler } from "@/test/fake-api";
import { problem, renderApp } from "@/test/render";
import { pageHolds } from "@/test/secrets";

/**
 * What an operator types while a save is on its way is theirs (PR 2.8, from the #17 review):
 * when the save comes back, the form compares what it sent with what it holds now and keeps
 * the difference as unsaved changes, on top of what the server stored.
 */

const KEPT = "Saved. What you changed while it was saving is not saved yet.";

/** Renders the app over `fake` with every PATCH held until `release()`, while `hold()` is on. */
function renderHeld(fake: FakeApi, path: string, answerHeld?: () => Response) {
  const answer = fetchHandler(fake);
  let held: Promise<void> | undefined;
  let open = () => {};
  const rendered = renderApp(async (request) => {
    if (held !== undefined && request.method === "PATCH") {
      await held;
      if (answerHeld !== undefined) return answerHeld();
    }
    return answer(request);
  }, path);
  return {
    ...rendered,
    hold: () => {
      held = new Promise((resolve) => {
        open = resolve;
      });
    },
    release: () => {
      held = undefined;
      open();
    },
  };
}

/** Waits until the console has sent `count` PATCH requests, held ones included. */
async function patchesSent(requests: readonly Request[], count: number) {
  await waitFor(() => expect(requests.filter((r) => r.method === "PATCH")).toHaveLength(count));
}

describe("edits made while a save is on its way", () => {
  it("are kept on an auth profile, and the next save sends them", async () => {
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("CDN token", ["cdn.example.com"]);
    const { hold, release, requests } = renderHeld(fake, `/settings/auth-profiles/${profile.id}`);
    const name = await screen.findByRole("textbox", { name: "Name" });
    await userEvent.clear(name);
    await userEvent.type(name, "Renamed token");

    hold();
    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await patchesSent(requests, 1);
    await userEvent.type(name, " 2");
    release();

    expect(await screen.findByText(KEPT)).toBeVisible();
    expect(screen.getByRole("textbox", { name: "Name" })).toHaveValue("Renamed token 2");
    expect(fake.authProfiles.get(profile.id)?.name).toBe("Renamed token");

    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => expect(fake.authProfiles.get(profile.id)?.name).toBe("Renamed token 2"));
    expect(fake.requests.filter((r) => r.method === "PATCH").map((r) => r.body)).toEqual([
      { version: 1, name: "Renamed token" },
      { version: 2, name: "Renamed token 2" },
    ]);
    expect(await screen.findByText(/^Saved\.$/)).toBeVisible();
  });

  it("are kept on an auth profile without keeping a credential that was saved", async () => {
    const user = userEvent.setup();
    const secret = "synthetic-replaced-value-9876";
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("CDN token", ["cdn.example.com"], {
      kind: "static",
      headers: { "x-token": "synthetic-seed-value" },
    });
    const { hold, release, requests } = renderHeld(fake, `/settings/auth-profiles/${profile.id}`);
    await user.click(await screen.findByRole("button", { name: "Replace credential" }));
    await user.type(screen.getByLabelText("Header 1 value"), secret);

    hold();
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    await patchesSent(requests, 1);
    await user.type(screen.getByRole("textbox", { name: "Name" }), " 2");
    release();

    expect(await screen.findByText(KEPT)).toBeVisible();
    expect(screen.getByRole("textbox", { name: "Name" })).toHaveValue("CDN token 2");
    // The credential went with the first save: the form is back to the stored names, and
    // holds the typed value nowhere.
    expect(screen.getByRole("button", { name: "Replace credential" })).toBeVisible();
    expect(pageHolds(secret)).toBe(false);

    await user.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => expect(fake.authProfiles.get(profile.id)?.name).toBe("CDN token 2"));
    const [, second] = fake.requests.filter((r) => r.method === "PATCH");
    expect(second?.body).toEqual({ version: 2, name: "CDN token 2" });
  });

  it("are kept on a stream's edit page, which stays open until they are saved", async () => {
    const fake = new FakeApi();
    const { channel } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
    ]);
    const { hold, release, router, requests } = renderHeld(fake, `/streams/${channel.id}/edit`);
    const name = await screen.findByRole("textbox", { name: /^Stream name/ });
    await userEvent.type(name, " HD");

    hold();
    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await patchesSent(requests, 1);
    await userEvent.type(name, " 2");
    release();

    expect(await screen.findByText(KEPT)).toBeVisible();
    expect(router.state.location.pathname).toBe(`/streams/${channel.id}/edit`);
    expect(screen.getByRole("textbox", { name: /^Stream name/ })).toHaveValue(
      "Example Sports 1 HD 2",
    );
    expect(fake.channels.get(channel.id)?.name).toBe("Example Sports 1 HD");

    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    expect(fake.requests.filter((r) => r.method === "PATCH").map((r) => r.body)).toEqual([
      { name: "Example Sports 1 HD", version: 1 },
      { name: "Example Sports 1 HD 2", version: 2 },
    ]);
  });

  it("are kept on an endpoint the save created, which the next save updates", async () => {
    const fake = new FakeApi();
    const { channel } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
    ]);
    const { hold, release, router, requests } = renderHeld(fake, `/streams/${channel.id}/edit`);
    await userEvent.click(await screen.findByRole("button", { name: "Add endpoint" }));
    const second = screen.getByRole("group", { name: "Endpoint 2" });
    await userEvent.type(within(second).getByRole("textbox", { name: "Name" }), "cdn-b");
    await userEvent.type(
      within(second).getByRole("textbox", { name: /^URL/ }),
      "https://cdn.example.com/live/master.m3u8",
    );

    // The create goes out; the rename of the stream after it is held.
    await userEvent.type(screen.getByRole("textbox", { name: /^Stream name/ }), " HD");
    hold();
    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await patchesSent(requests, 1);
    await userEvent.type(within(second).getByRole("textbox", { name: "Name" }), "-2");
    release();
    expect(await screen.findByText(KEPT)).toBeVisible();

    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await waitFor(() => expect(router.state.location.pathname).toBe(`/streams/${channel.id}`));
    const created = [...fake.endpoints.values()].filter((e) => e.channel_id === channel.id);
    expect(created.map((e) => e.name).sort()).toEqual(["cdn-b-2", "primary"]);
    expect(fake.requests.filter((r) => r.method === "POST").length).toBe(1);
  });

  it("are kept on a stream's edit page when the save fails", async () => {
    const fake = new FakeApi();
    const { channel } = fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://origin.example.com/live/master.m3u8" },
    ]);
    const { hold, release, requests } = renderHeld(fake, `/streams/${channel.id}/edit`, () =>
      problem(503, "unavailable", "the database is failing over"),
    );
    const name = await screen.findByRole("textbox", { name: /^Stream name/ });
    await userEvent.type(name, " HD");

    hold();
    await userEvent.click(screen.getByRole("button", { name: "Save changes" }));
    await patchesSent(requests, 1);
    await userEvent.type(name, " 2");
    release();

    expect(await screen.findByText(/the database is failing over/)).toBeVisible();
    expect(screen.getByRole("textbox", { name: /^Stream name/ })).toHaveValue(
      "Example Sports 1 HD 2",
    );
  });
});
