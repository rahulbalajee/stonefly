# 0010. TypeScript 7 for the app, an isolated package for client generation

- Status: accepted
- Date: 2026-11-23

## Context

TypeScript 7 is the native compiler and the current release. It no longer ships the
JavaScript compiler API. openapi-typescript, which generates the API client types, uses that
API and declares support for TypeScript 5 only. Because TypeScript is its peer dependency,
pnpm overrides and package extensions cannot give it a different version inside the app.

## Decision

`web/` is a pnpm workspace. The app type-checks with TypeScript 7. `web/codegen` is a separate
package with TypeScript 5.9 and openapi-typescript, where the peer dependency resolves on its
own. `strictPeerDependencies` stays on.

## Consequences

Fast type checks on the current compiler, and generation on a version the generator supports.
Merge `codegen` back into the app once openapi-typescript supports TypeScript 7.
