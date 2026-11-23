# 0005. The console is a static single-page app

- Status: accepted
- Date: 2026-11-23

## Context

The console is an authenticated, data-dense operations tool. It has no SEO requirement and
no first-paint requirement that server rendering would meet better.

## Decision

React with TypeScript, built by Vite into static files and served by unprivileged nginx with
a strict Content Security Policy. TanStack Router keeps view state in the URL; TanStack Query
handles caching and refresh. Components are our own, styled with Tailwind on Base UI
primitives. The API client types are generated from the committed OpenAPI document.

## Consequences

No Node.js server to run, patch or scale in production. The API and the console deploy
separately and meet on one origin through the Gateway, so there is no CORS to configure.
