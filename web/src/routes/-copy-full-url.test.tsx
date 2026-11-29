import { screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { examplePoll, exampleRequest, exampleSample, FakeApi, fetchHandler } from "@/test/fake-api";
import { renderApp } from "@/test/render";

/** The endpoint URL's own token: what "Copy full URL" puts back, and never on the history. */
const TOKEN = "synthetic-url-token-5678";

function seed() {
  const fake = new FakeApi();
  const { channel, endpoints } = fake.addChannel("Example Sports 1", {}, [
    { name: "cdn-b", url: `https://cdn.example.net/live/master.m3u8?token=${TOKEN}` },
  ]);
  const [cdnB] = endpoints;
  if (cdnB === undefined) throw new Error();
  fake.setStatus(cdnB.id, "up", "all checks pass");
  return { fake, channel, cdnB };
}

/** How often the page holds `text`, markup and control values together. */
function occurrences(text: string): number {
  return document.documentElement.outerHTML.split(text).length - 1;
}

/** "Copied" said in a live region, inside `container`, in these words. */
async function saidCopied(container: HTMLElement, words: string): Promise<void> {
  const said = await within(container).findByText(words);
  expect(said.closest('[role="status"]')).not.toBeNull();
}

/** What a copy the server filled says: its hidden pieces are the endpoint URL's. */
const FILLED =
  "Copied the full URL to the clipboard. Its hidden pieces came from the endpoint's URL, so if this request had a token of its own, the copy has the endpoint's instead.";

function history(): HTMLElement {
  return screen.getByRole("region", { name: "History" });
}

describe("Copy full URL", () => {
  it("copies a request's URL with the endpoint URL's token filled back, and never shows it", async () => {
    const user = userEvent.setup();
    const { fake, channel, cdnB } = seed();
    fake.polls.set(cdnB.id, [examplePoll("2027-01-15T07:59:40Z", "up")]);
    renderApp(fetchHandler(fake), `/streams/${channel.id}?endpoint=${cdnB.id}`);

    const rounds = await screen.findByRole("table", { name: "Reload rounds, newest first" });
    const round = within(rounds).getAllByRole("row")[1] as HTMLElement;
    await user.click(within(round).getByText("2 requests"));
    // The endpoints table shows the endpoint's URL whole (it is readable there); count what
    // is on the page before the copy, so the test sees whether the copy added any.
    await screen.findByRole("table", { name: "Endpoints" });
    const before = occurrences(TOKEN);
    const [first] = within(round).getAllByRole("button", { name: "Copy full URL" });
    if (first === undefined) throw new Error("no Copy full URL button");
    await user.click(first);

    await saidCopied(round, FILLED);
    expect(await navigator.clipboard.readText()).toBe(
      `https://cdn.example.net/live/720p/index.m3u8?token=${TOKEN}`,
    );
    // The server filled it from the URL as the log shows it; the page holds the result nowhere.
    const asked = fake.requests.filter((r) => r.url.endsWith(`/endpoints/${cdnB.id}/full-url`));
    expect(asked.map((r) => [r.method, r.body])).toEqual([
      ["POST", { url: "https://cdn.example.net/live/720p/index.m3u8?token=REDACTED" }],
    ]);
    expect(history().outerHTML).not.toContain(TOKEN);
    expect(occurrences(TOKEN)).toBe(before);
  });

  it("copies a segment download's URL too", async () => {
    const user = userEvent.setup();
    const { fake, channel, cdnB } = seed();
    fake.samples.set(cdnB.id, [exampleSample("2027-01-15T07:59:30Z", 18_451)]);
    renderApp(fetchHandler(fake), `/streams/${channel.id}?endpoint=${cdnB.id}&log=samples`);

    const downloads = await screen.findByRole("table", { name: "Segment downloads, newest first" });
    const row = within(downloads).getAllByRole("row")[1] as HTMLElement;
    await user.click(within(row).getByRole("button", { name: "Copy full URL" }));
    await saidCopied(row, FILLED);
    expect(await navigator.clipboard.readText()).toBe(
      `https://cdn.example.net/live/360p/segment_18451.ts?token=${TOKEN}`,
    );
    expect(history().outerHTML).not.toContain(TOKEN);
  });

  it("says why a URL the server cannot fill was not copied, and copies nothing", async () => {
    const user = userEvent.setup();
    const { fake, channel, cdnB } = seed();
    // A rendition on another CDN: none of its pieces come from the endpoint's URL.
    const poll = examplePoll("2027-01-15T07:59:40Z", "up");
    const [read] = poll.renditions;
    if (read === undefined) throw new Error();
    read.request = {
      ...exampleRequest("720p/index.m3u8", 200),
      url: "https://edge.example.org/live/720p/index.m3u8?token=REDACTED",
    };
    fake.polls.set(cdnB.id, [poll]);
    await navigator.clipboard.writeText("what was there before");
    renderApp(fetchHandler(fake), `/streams/${channel.id}?endpoint=${cdnB.id}`);

    const rounds = await screen.findByRole("table", { name: "Reload rounds, newest first" });
    const round = within(rounds).getAllByRole("row")[1] as HTMLElement;
    await user.click(within(round).getByText("2 requests"));
    const [first] = within(round).getAllByRole("button", { name: "Copy full URL" });
    if (first === undefined) throw new Error("no Copy full URL button");
    await user.click(first);

    expect(await within(round).findByRole("alert")).toHaveTextContent(
      "Not copied: this URL is not on the scheme, host and port of the endpoint's URL, so none of its pieces come from there.",
    );
    expect(await navigator.clipboard.readText()).toBe("what was there before");
    expect(within(round).queryByText(/Copied/)).not.toBeInTheDocument();
  });

  it("copies a URL with nothing redacted as it is, without asking the server", async () => {
    const user = userEvent.setup();
    const { fake, channel, cdnB } = seed();
    const poll = examplePoll("2027-01-15T07:59:40Z", "up");
    const [read] = poll.renditions;
    if (read === undefined) throw new Error();
    read.request = {
      ...exampleRequest("720p/index.m3u8", 200),
      url: "https://edge.example.org/live/720p/index.m3u8",
    };
    fake.polls.set(cdnB.id, [poll]);
    renderApp(fetchHandler(fake), `/streams/${channel.id}?endpoint=${cdnB.id}`);

    const rounds = await screen.findByRole("table", { name: "Reload rounds, newest first" });
    const round = within(rounds).getAllByRole("row")[1] as HTMLElement;
    await user.click(within(round).getByText("2 requests"));
    const [first] = within(round).getAllByRole("button", { name: "Copy full URL" });
    if (first === undefined) throw new Error("no Copy full URL button");
    await user.click(first);

    await waitFor(async () =>
      expect(await navigator.clipboard.readText()).toBe(
        "https://edge.example.org/live/720p/index.m3u8",
      ),
    );
    // Nothing was filled, so nothing in it came from the endpoint's URL.
    await saidCopied(round, "Copied the full URL to the clipboard.");
    expect(within(round).queryByText(/hidden pieces/)).not.toBeInTheDocument();
    expect(fake.requests.some((r) => r.url.endsWith("/full-url"))).toBe(false);
  });
});
