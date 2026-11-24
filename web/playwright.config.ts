import { defineConfig, devices } from "@playwright/test";

/**
 * Two modes:
 * - Default: serves the production build with `vite preview` and answers API calls in the
 *   test itself. Runs anywhere, including CI, with no backend.
 * - STONEFLY_E2E_BASE_URL set: runs against a deployed stack (for example the kind cluster)
 *   with the real API.
 *
 * STONEFLY_E2E_PORT moves the preview server off 4173, so several checkouts (git worktrees)
 * can run their browser tests at once. Locally an existing server on the port is reused, so
 * each checkout needs its own port, or it tests another checkout's build.
 */
const externalBaseUrl = process.env["STONEFLY_E2E_BASE_URL"];
const port = previewPort(process.env["STONEFLY_E2E_PORT"]);

function previewPort(raw: string | undefined): number {
  if (raw === undefined || raw === "") {
    return 4173;
  }
  const parsed = Number(raw);
  if (!Number.isInteger(parsed) || parsed < 1024 || parsed > 65535) {
    throw new Error(`STONEFLY_E2E_PORT must be a port number from 1024 to 65535, not ${raw}`);
  }
  return parsed;
}

export default defineConfig({
  testDir: "./e2e",
  fullyParallel: true,
  forbidOnly: process.env["CI"] !== undefined,
  retries: process.env["CI"] === undefined ? 0 : 1,
  reporter: process.env["CI"] === undefined ? "list" : [["list"], ["html", { open: "never" }]],
  use: {
    baseURL: externalBaseUrl ?? `http://127.0.0.1:${port}`,
    trace: "retain-on-failure",
    ignoreHTTPSErrors: externalBaseUrl !== undefined,
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
  ...(externalBaseUrl === undefined
    ? {
        webServer: {
          command: `pnpm run build && pnpm exec vite preview --host 127.0.0.1 --port ${port}`,
          url: `http://127.0.0.1:${port}`,
          reuseExistingServer: process.env["CI"] === undefined,
          timeout: 120_000,
        },
      }
    : {}),
});
