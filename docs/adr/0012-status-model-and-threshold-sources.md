# 0012. Judge streams with pure checks, four statuses and sourced thresholds

- Status: accepted
- Date: 2026-11-23

## Context

Stonefly replaces a monitor that pages people. A false "down" wakes someone at night; a missed
one leaves viewers on a frozen picture. Brightcove already runs three rules for the same
question, and they mostly agree: the NOC console's egress rule
(`blive_noc-console/internal/domain/egress.go`), `NOC-scripts/live-stream-health.py`, and the
playback monitor page of the stream-health skill. Each was tuned against real incidents. None
was tested against a stream behind a CDN cache, which is how viewers, and so the probe, see
every stream.

## Decision

### Status model

- An endpoint is `up`, `degraded`, `down` or `unknown`. Each check gives a verdict (ok, warn,
  fail, unknown); a fail makes the endpoint down, a warn degraded, and the reason is that of
  the first such check in a fixed priority order (unreachable, invalid, ended, stalled, rate,
  live edge, segments missing, segments slow, renditions missing, cadence).
- `unknown` is never `down`. An endpoint is unknown until its first successful read, and it
  becomes unknown again when reports stop for longer than the larger of 15 s and three target
  durations. What was measured before the gap is forgotten, successes included, so nothing is
  judged across it and only a fresh successful read brings it back. A blind monitor must not
  page.
- A read is successful only when the playlist can be paced: one without a positive target
  duration is recorded as an invalid read, whichever reader produced it. Observations that
  arrive out of order (reads, ladder reads, segment samples) never rewind newer ones.
- Down needs evidence. When the ladder lists renditions nobody read (the Light profile reads
  only the top and bottom ones), every probed rendition failing is a warning: the others may
  still play. The agent then reads the whole ladder, and the verdict over every rendition
  follows within about 15 s.
- A channel takes the worst known status of its endpoints, and is unknown only when all of
  them are.
- The endpoint is judged after every observation in a report, in time order, and each change
  carries the time of the observation that caused it. How an agent batches its reports never
  changes the transitions: a property test feeds one stream in reports of 0.5 to 3 s and of 10
  to 60 s and requires the same sequence of changes.
- Checks are pure functions of the observation history and the thresholds, with "now" passed
  in. A new check is a new `Check` implementation and a `CheckKind`; the state machine does
  not change.

### Thresholds and their sources

Every threshold is a field of `Thresholds`, can be overridden per endpoint, and is validated so
an override cannot make a check meaningless. TD is the target duration, segdur the segment
duration.

| Rule | Default | Source |
|---|---|---|
| Playlist not advancing | warn past 2.5 TD, fail past 4 TD, between successful reads | playback monitor page |
| Failed reads | warn after 2 in a row, fail when they span more than 15 s (first to latest failure); while the ladder lists renditions nobody read, every probed one failing is at most a warning | playback monitor page |
| Production rate | warn outside 0.4x to 2x of real time, judged once reads span 2 TD, over the last 2 min (4 TD when longer) | egress.go |
| Live edge behind | fail above 3 segdur when growing; warn when steady above 6 segdur | egress.go, live-stream-health.py |
| Live edge trend | least-squares rise of more than 2 segdur over a 2 min window spanning at least the larger of 30 s and 8 segdur | ours (below) |
| Timestamps ahead | warn more than 1 segdur ahead of the clock | egress.go |
| Agent clock | the live edge is not judged while the agent's clock is more than 1 s off the server's | ours |
| Segments | missing: warn on one, fail on two in a row; slow: a download taking 0.8 of the segment's duration or more warns, 1.0 or more fails, two samples in a row. A sample of the other kind ends either run | the NOC's Speed % (download time over segment duration) |
| Declared gaps | a segment the playlist declares as having no media (`EXT-X-GAP`) within 2 min of the newest warns | RFC 8216bis 4.4.4.7 |
| Cadence | segment durations spreading by 1 s or more warn, discontinuities excluded | egress.go |
| Ladder change | a rendition gone from the ladder for 5 min, timed per rendition, is accepted as removed | ours |

### Deliberate differences from the rules we port

`crates/domain/tests/conformance.rs` ports the `TestAssessEgress` cases and records these:

1. **Stall.** The console calls a sequence frozen over one 16 s pair of pulls red. A playlist
   behind a CDN cache can show no new segment for about two TD while healthy, so Stonefly uses
   the playback page's 2.5 and 4 TD.
2. **Failures.** The console calls one failed pull red. One dropped request must not page, so
   Stonefly warns after two and fails on a span over 15 s.
3. **Live edge trend.** The console compares the current lag with the mean of the window's
   oldest third and calls a rise of one segdur growth. A property test simulating a healthy
   stream behind a cache of 0.5 to 2.5 segments showed that rule failing it: the cache makes
   the lag a sawtooth, and the reload cadence (one TD) beating against shorter segments (3.84 s
   under a 4 s target, 6.006 s under 7 s) drifts the lag by up to a segment for minutes.
   Comparing thirds by their means and by their minima also failed. A least-squares fit over a
   span of at least 8 segdur, with growth above 2 segdur, passed 5,000 cases. It still fails
   every growth case of `TestAssessEgress`, and at 6 s segments it catches an origin running
   about 10% slow within two minutes.

Not ported: the MediaPackage active-input switch, which needs platform signals (Phase 8).

## Consequences

The rules are deterministic and replayable: a recorded session gives the same transitions
every time, which is what the conformance and property tests rely on. A stalled stream behind
a cache goes down after 4 TD (24 s at 6 s segments) rather than the console's 16 s; a single
failed read no longer pages. Revisit a threshold when an incident shows it too slow or too
eager, and record the incident here.
