import { readFileSync } from "node:fs";

/**
 * The Content Security Policy the console's web server sends in production, read from
 * nginx.conf. `vite preview`, the browser tests' server, sends it too (vite.config.ts), so the
 * tests hold the build to the very policy a cluster serves it under.
 */
export function productionCsp(): string {
  const conf = readFileSync(new URL("../nginx.conf", import.meta.url), "utf8");
  const policy = /^\s*set \$csp "([^"]+)";$/m.exec(conf)?.[1];
  if (policy === undefined) throw new Error("nginx.conf no longer sets $csp");
  return policy;
}
