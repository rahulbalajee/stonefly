import { defineConfig, devices } from "@playwright/test";

/**
 * Two modes:
 * - Default: serves the production build with `vite preview` and answers API calls in the
 *   test itself. Runs anywhere, including CI, with no backend.
 * - STONEFLY_E2E_BASE_URL set: runs against a deployed stack (for example the kind cluster)
 *   with the real API.
 */
const externalBaseUrl = process.env["STONEFLY_E2E_BASE_URL"];
const port = 4173;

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
