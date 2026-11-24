import { createFileRoute, redirect } from "@tanstack/react-router";

/** Settings has no page of its own: open its first section. */
export const Route = createFileRoute("/settings/")({
  beforeLoad: () => {
    throw redirect({ to: "/settings/auth-profiles", replace: true });
  },
});
