import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { FakeApi, fetchHandler } from "@/test/fake-api";
import { renderApp } from "@/test/render";

const SECRET_HEADER = "synthetic-header-secret-7f3a";
const SECRET_BEARER = "synthetic-bearer-secret-91c2";

function render(fake: FakeApi, path: string) {
  return renderApp(fetchHandler(fake), path);
}

/** Every value a secret could hide in: the markup, the text, and each control's live value. */
function pageHolds(secret: string): boolean {
  const controls = [...document.querySelectorAll("input, textarea, select")] as (
    | HTMLInputElement
    | HTMLTextAreaElement
    | HTMLSelectElement
  )[];
  return (
    document.documentElement.outerHTML.includes(secret) ||
    (document.body.textContent ?? "").includes(secret) ||
    controls.some((control) => control.value.includes(secret))
  );
}

describe("adding an auth profile", () => {
  it("sends the secret once and never shows it again", async () => {
    const fake = new FakeApi();
    const user = userEvent.setup();
    const { router } = render(fake, "/settings/auth-profiles/new");

    await user.type(await screen.findByRole("textbox", { name: "Name" }), "CDN token");
    await user.type(screen.getByRole("textbox", { name: "Host 1" }), "*.example.com");
    await user.type(screen.getByRole("textbox", { name: "Header 1 name" }), "X-Token");
    const value = screen.getByLabelText("Header 1 value");
    expect(value).toHaveAttribute("type", "password");
    expect(value).toHaveAttribute("autocomplete", "off");
    await user.type(value, SECRET_HEADER);
    await user.type(screen.getByLabelText("Bearer token"), SECRET_BEARER);
    await user.click(screen.getByRole("button", { name: "Add auth profile" }));

    // The profile's page opens and says what is set, by name only.
    await screen.findByRole("heading", { level: 2, name: "CDN token" });
    const [profile] = [...fake.authProfiles.values()];
    expect(router.state.location.pathname).toBe(`/settings/auth-profiles/${profile?.id}`);
    expect(screen.getByText(/Every request sends header x-token, a bearer token/)).toBeVisible();
    expect(fake.storedSecrets.get(profile?.id ?? "")).toMatchObject({
      headers: { "X-Token": SECRET_HEADER },
      bearer_token: SECRET_BEARER,
    });
    expect(pageHolds(SECRET_HEADER)).toBe(false);
    expect(pageHolds(SECRET_BEARER)).toBe(false);

    // Replacing the credential starts from the names, never the values.
    await user.click(screen.getByRole("button", { name: "Replace credential" }));
    expect(screen.getByRole("textbox", { name: "Header 1 name" })).toHaveValue("x-token");
    expect(screen.getByLabelText("Header 1 value")).toHaveValue("");
    expect(screen.getByLabelText("Bearer token")).toHaveValue("");
    expect(pageHolds(SECRET_HEADER)).toBe(false);

    // And the list shows names only.
    await user.click(
      within(screen.getByRole("navigation", { name: "Breadcrumb" })).getByRole("link", {
        name: "Auth profiles",
      }),
    );
    await screen.findByRole("table", { name: "Auth profiles" });
    expect(pageHolds(SECRET_HEADER)).toBe(false);
    expect(pageHolds(SECRET_BEARER)).toBe(false);
  });

  it("shows a value while asked to, so it can be checked before saving", async () => {
    const user = userEvent.setup();
    render(new FakeApi(), "/settings/auth-profiles/new");
    const value = await screen.findByLabelText("Header 1 value");
    await user.type(value, "synthetic");
    const toggle = screen.getByRole("button", { name: "Show header 1 value" });
    await user.click(toggle);
    expect(value).toHaveAttribute("type", "text");
    expect(screen.getByRole("button", { name: "Hide header 1 value" })).toHaveAttribute(
      "aria-pressed",
      "true",
    );
  });

  it("puts a refused header name on the row that was sent in that position", async () => {
    const fake = new FakeApi();
    const user = userEvent.setup();
    render(fake, "/settings/auth-profiles/new");

    await user.type(await screen.findByRole("textbox", { name: "Name" }), "CDN token");
    await user.type(screen.getByRole("textbox", { name: "Host 1" }), "cdn.example.com");
    await user.type(screen.getByRole("textbox", { name: "Header 1 name" }), "X-Token");
    await user.type(screen.getByLabelText("Header 1 value"), "synthetic-a");
    await user.click(screen.getByRole("button", { name: "Add header" }));
    await user.type(screen.getByRole("textbox", { name: "Header 2 name" }), "Bad Name");
    await user.type(screen.getByLabelText("Header 2 value"), "synthetic-b");
    await user.click(screen.getByRole("button", { name: "Add auth profile" }));

    const summary = await screen.findByRole("alert");
    expect(summary).toHaveTextContent("Header 2: the name must be an HTTP token");
    expect(screen.getByRole("textbox", { name: "Header 2 name" })).toBeInvalid();
    expect(screen.getByRole("textbox", { name: "Header 1 name" })).toBeValid();
    expect(fake.authProfiles.size).toBe(0);
  });
});

describe("an existing auth profile", () => {
  function seeded() {
    const fake = new FakeApi();
    const profile = fake.addAuthProfile("CDN token", ["cdn.example.com"], {
      kind: "static",
      headers: { "x-token": "synthetic-seed-value" },
    });
    return { fake, profile };
  }

  it("changes its hosts without touching the stored credential", async () => {
    const { fake, profile } = seeded();
    const user = userEvent.setup();
    render(fake, `/settings/auth-profiles/${profile.id}`);

    await user.click(await screen.findByRole("button", { name: "Add host" }));
    await user.type(screen.getByRole("textbox", { name: "Host 2" }), "*.example.net");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(await screen.findByText("Saved.")).toBeInTheDocument();
    const patch = fake.requests.find((r) => r.method === "PATCH");
    expect(patch?.body).toEqual({
      version: 1,
      allowed_hosts: ["cdn.example.com", "*.example.net"],
    });
    expect(fake.storedSecrets.get(profile.id)).toMatchObject({
      headers: { "x-token": "synthetic-seed-value" },
    });
  });

  it("recovers from a version conflict keeping the operator's edit", async () => {
    const { fake, profile } = seeded();
    const user = userEvent.setup();
    render(fake, `/settings/auth-profiles/${profile.id}`);

    const name = await screen.findByRole("textbox", { name: "Name" });
    await user.clear(name);
    await user.type(name, "CDN token 2");
    fake.authProfiles.set(profile.id, { ...profile, version: 2, allowed_hosts: ["*.example.com"] });
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    const notice = await screen.findByRole("alert");
    expect(notice).toHaveTextContent("Someone else changed this while you were editing");
    await user.click(within(notice).getByRole("button", { name: "Load theirs, keep my edits" }));
    await waitFor(() =>
      expect(screen.getByRole("textbox", { name: "Host 1" })).toHaveValue("*.example.com"),
    );
    expect(screen.getByRole("textbox", { name: "Name" })).toHaveValue("CDN token 2");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(await screen.findByText("Saved.")).toBeInTheDocument();
    expect(fake.authProfiles.get(profile.id)).toMatchObject({
      name: "CDN token 2",
      allowed_hosts: ["*.example.com"],
      version: 3,
    });
  });

  it("explains why it cannot be deleted while an endpoint uses it", async () => {
    const { fake, profile } = seeded();
    fake.addChannel("Example Sports 1", {}, [
      { name: "primary", url: "https://cdn.example.com/a.m3u8", auth_profile_id: profile.id },
    ]);
    const user = userEvent.setup();
    render(fake, `/settings/auth-profiles/${profile.id}`);

    const usedBy = await screen.findByRole("region", { name: "Used by" });
    expect(await within(usedBy).findByRole("link", { name: "primary" })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Delete" }));
    const dialog = await screen.findByRole("alertdialog");
    await user.click(within(dialog).getByRole("button", { name: "Delete auth profile" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "the auth profile is used by 1 endpoint",
    );
    expect(fake.authProfiles.has(profile.id)).toBe(true);
  });
});
