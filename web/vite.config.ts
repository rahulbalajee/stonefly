import { fileURLToPath } from "node:url";
import tailwindcss from "@tailwindcss/vite";
import { tanstackRouter } from "@tanstack/router-plugin/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vitest/config";
import { productionCsp } from "./e2e/production-csp.ts";

// The API listens on 8080 under `just run-api`. Same-origin `/api` calls in every
// environment: Vite proxies them here, the Gateway routes them in a cluster.
const apiTarget = process.env["STONEFLY_API_URL"] ?? "http://127.0.0.1:8080";

export default defineConfig({
  plugins: [
    // Must run before the React plugin: it generates src/routeTree.gen.ts.
    tanstackRouter({ target: "react", autoCodeSplitting: true }),
    react(),
    tailwindcss(),
  ],
  resolve: {
    alias: { "@": fileURLToPath(new URL("./src", import.meta.url)) },
  },
  server: {
    port: 5173,
    strictPort: true,
    proxy: { "/api": { target: apiTarget, changeOrigin: false } },
  },
  preview: {
    port: 4173,
    strictPort: true,
    // The production policy, so the browser tests run the build under it: a script or a style
    // the policy blocks is a browser error there, and fails them as it would fail in a cluster.
    headers: { "Content-Security-Policy": productionCsp() },
  },
  build: {
    sourcemap: true,
    target: "es2023",
    rolldownOptions: {
      output: {
        // Libraries change far less often than our code. Separate chunks keep them cached in
        // browsers across Stonefly releases.
        codeSplitting: {
          groups: [
            {
              debugName: "libraries",
              name: (id) => {
                if (/node_modules[\\/](react|react-dom|scheduler)[\\/]/.test(id)) return "react";
                if (/node_modules[\\/]/.test(id)) return "vendor";
                return null;
              },
            },
          ],
        },
      },
    },
  },
  test: {
    environment: "jsdom",
    setupFiles: ["./src/test/setup.ts"],
    include: ["src/**/*.test.{ts,tsx}"],
    restoreMocks: true,
  },
});
