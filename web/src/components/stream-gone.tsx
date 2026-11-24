import { Link } from "@tanstack/react-router";

/** A stream that no longer exists, usually deleted by someone else. */
export function StreamGone() {
  return (
    <div className="flex flex-col items-start gap-2">
      <h1 className="text-xl font-semibold">Stream not found</h1>
      <p className="text-muted">It may have been deleted.</p>
      <Link to="/" className="text-accent underline underline-offset-4">
        Go to the overview
      </Link>
    </div>
  );
}
