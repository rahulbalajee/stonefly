/**
 * A measure the endpoint has not got (no live-edge lag without program dates, no speed before
 * a timed download): the same words the strip's legend uses for a minute without reads.
 */
export function NoData() {
  return <span className="text-muted">No data</span>;
}
