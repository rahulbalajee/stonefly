# 0012. Judge streams with pure checks, four statuses and sourced thresholds

- Status: accepted
- Date: 2026-11-23
- Amended: 2026-11-24 (live edge growth measured against the playlist's staleness; a timeline
  break the playlist signals, with a timestamp jump, starts the live edge afresh, and so does a
  read that cannot show whether the timestamps jump before segments it lists first)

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
| Live edge behind | fail above 3 segdur when it has grown more than staleness explains (next row); warn when steady above 6 segdur | egress.go, live-stream-health.py |
| Live edge growth | at two reads in a row that each list a new segment, the lag less the time since the previous successful read exceeds the lowest lag of the last 150 TD (never less than the 2 min trend window) by more than 1 segdur plus 0.25 TD. Reads that list no new segment never count as growth, and a sequence restart starts the measurement afresh | ours (below) |
| Live edge timeline break | a break the playlist signals (HLS `EXT-X-DISCONTINUITY`) across which the timestamps jump by more than 0.25 TD either way starts the measurement afresh, as a restart does, at the read that first lists the segment after it. A smaller or unknown jump, a break already listed, and a jump the playlist does not signal change nothing: the last is still growth. A read that lists new segments without showing whether the timestamps jump before them (missed reads moved the window past them, or an HLS delta update skipped them) starts it afresh too | ours, owner decision 2026-11-24 (below) |
| Live edge trend | judged at all (rather than "measuring") once the 2 min window holds 3 earlier samples spanning the larger of 30 s and 8 segdur | ours |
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
3. **Live edge growth.** The console compares the current lag with the mean of the window's
   oldest third and calls a rise of one segdur growth. Stonefly measures growth against what
   a playlist's staleness can explain, because a CDN cache makes any trend of the raw lag
   unreliable (see "Why the lag aliases" below). The console's rule, comparisons of thirds
   by their means and by their minima, and then a least-squares fit over 2 min with growth
   above 2 segdur all failed healthy cached streams in property tests; the least-squares fit
   passed 5,000 random cases and then failed one in CI (3.84 s segments, a TTL of 0.996
   segments, reloads every 4 s). The bound below cannot fail a healthy stream behind one
   cache, whatever the TTL and the reload cadence. It still fails every growth case of
   `TestAssessEgress`.

#### Why the lag aliases

A measured lag is the stream's latency plus the playlist's staleness: how old the newest
segment is when the agent reads it. Behind a cache with TTL `T` that staleness is a sawtooth
between 0 and one segdur plus `T`: the cached copy ages for `T` seconds, then refreshes. The
agent samples it once per reload. When the reload interval is close to `T` (or to a multiple
or a half of it), each read finds the copy a little older than the read before, so the
samples climb slowly for minutes and then drop: the read cadence aliases the sawtooth into a
ramp whose period is about `1 / |1/T - 1/interval|` seconds (88 s for a 3.83 s TTL read every
4 s). A second, slower alias runs between `T` and the segment duration, with a period of about
`1 / |1/T - 1/segdur|` seconds: the cache refreshes a little earlier against each new segment
until it misses one and jumps a whole segment. In the CI case both lined up: the lag
rose from 8 s to 16 s over 88 s, a clean ramp, on a healthy stream. Over any window shorter
than the alias period no statistic of the lag alone can tell that ramp from a slow encoder,
and the alias period has no upper bound (it grows as the interval approaches `T`).

So Stonefly bounds the staleness instead of filtering it. The lowest lag in the window is at
least the stream's latency then. A read that first lists a segment saw it within the time
since the previous successful read (which did not list it) of its arrival in the copy that
served the read, and that copy's newest segment is never more than one segment older than the
origin's. So that read's lag, less the time since the previous read, is at most the latency
plus one segdur. Exceeding the floor by more than that, at two new segments in a row, proves
the latency grew. A sweep of 90,160 healthy simulated runs (segments of 1 to 10 s, TTLs of 0
and 0.50 to 2.50 segments in steps of 0.01, RFC, jittered and fixed reload cadences including
0.97 to 1.03 times the TTL, its half and its double) took 6,557 down under the least-squares
rule and none under this one (`crates/domain/tests/live_edge_sweep.rs`).

The price is time. A slow encoder must build up more lag than the staleness bound, about two
segdur and a reload interval, and growth is measured from a floor up to 150 TD old. Measured on
the simulator with RFC reload pacing (`slow_encoders` and `growth_window_tradeoff` in
`live_edge_sweep.rs`): the range over cache TTLs of 0, 0.5, 1 and 2.5 segments of the worst
of three cache phases, in seconds from the encoder turning slow to down, then the longest time
from it returning to real time without catching up to the stream leaving down. "Never" means
not within 30 minutes. Before is the least-squares rule this replaced.

| Segment | Encoder | Before: down after / clears within | After: down after / clears within |
|---|---|---|---|
| 4 s | 0.85x | 44 to 70 / 84 | 62 to 86 / 564 |
| 4 s | 0.9x | 62 to 98 / 70 | 88 to 122 / 538 |
| 4 s | 0.95x | never | 164 to 238 / 484 |
| 4 s | 0.97x | never | 264 to 390 / 388 |
| 6 s | 0.85x | 63 to 99 / 72 | 93 to 129 / 837 |
| 6 s | 0.9x | 93 to 153 / 42 | 132 to 183 / 807 |
| 6 s | 0.95x | never | 246 to 357 / 717 |
| 6 s | 0.97x | never | 396 to 585 / 591 |
| 10 s | 0.85x | 175 to 265 / 45 | 155 to 215 / 1,395 |
| 10 s | 0.9x | never | 220 to 305 / 1,345 |
| 10 s | 0.95x | never | 410 to 595 / 1,195 |
| 10 s | 0.97x | never | 660 to 975 / 930 |

A fast starve is called up to 30 s later than before at 4 to 6 s segments, and earlier at 10
s; slow ones, which the old rule never called at 4 s segments or longer, are caught. In
exchange, once the lag stops rising the stream stays down until the old floor leaves the
window, up to about 150 TD, where the old rule cleared within 2 min. The same holds for a lag
that jumps up and holds without a sequence restart or a signalled timeline break (next
section). The window is the one knob between the two: at 50 TD the stream clears within about
40 to 50 TD but 0.97x is never caught; 0.97x needs at least 100 TD (85 TD failed the property
test, 100 TD passed 100,000 cases), which
clears within about 90 TD. The HTTP `Age` header would remove the cache's share of the bound
and shorten both times; it is not used yet.

The owner chose these trade-offs on 2026-11-24, with the measurements above in front of him:
the window stays at 150 TD, so a 0.97x encoder is caught with headroom, and the longer red
after a recovery that never catches up is accepted until the `Age` correction lands; fast
starves going red up to 30 s later are accepted in exchange for no cache false reds; and the
live edge reading "measuring" after a sequence restart (about 48 s at 6 s segments, while the
stall and availability checks keep judging) is accepted. Also on 2026-11-24 he approved
measuring the live edge afresh, exactly as after a restart, when the playlist signals a
timeline break across which the timestamps jump (encoder clock steps and failovers normally
signal it: HLS `EXT-X-DISCONTINUITY`, later a DASH period), while a jump the playlist does not
signal still counts as falling behind and a signalled break without a jump (the wraps of
looping media) resets nothing. The `Age` correction is the next step on this rule: the fetcher
already records the header (ADR 0016), and the agent (PR 1.5) is where a read would carry it.

#### Signalled timeline breaks

An encoder whose clock is stepped, or a failover to a pipeline whose clock differs, moves the
timestamps without restarting the sequence. Stepped back, the lag jumps up and holds, which the
growth rule cannot tell from an encoder that fell behind at once, so the live edge stayed down
for up to 150 TD (pinned by
`a_clock_step_back_reads_as_falling_behind_until_the_growth_window_passes` in
`crates/testkit/tests/origin_rules.rs`). Encoders normally signal such a step: HLS puts
`EXT-X-DISCONTINUITY` on the first segment of the new timeline (and DASH starts a new period).
So the rendition snapshot says where the playlist's timeline breaks, in its own terms
(`TimelineBreak`: the first segment after the break and how far the timestamps jump across it,
known when both sides are timestamped), and the live edge reads it:

- **A signalled break with a jump starts the measurement afresh**, exactly as a sequence
  restart does: the lags measured before it are dropped, the trend reads "measuring" until the
  new timeline spans its minimum (about 8 segdur, at least 30 s), and the verdict names the
  break while it explains that. Both directions count: stepped back the old floor would read as
  growth; stepped ahead the old samples say nothing about the new timeline's latency and the
  trend would span two timelines.
- **The jump must exceed the growth margin, 0.25 TD, either way.** A step back within the margin
  cannot pass for growth on its own: a sighting exceeds the floor by at most a segdur plus the
  step, and the test allows a segdur plus the margin. Breaks whose timestamps run on (a loop of
  the same media, as the fake origin's rendered media does at every wrap, or a well-made splice)
  measure zero to within rounding and are measured through. A break whose jump is unknown
  because the playlist does not timestamp both sides is no evidence of a new timeline either;
  one whose earlier side the read no longer lists is unseen, below.
- **A break acts once**, at the read that first lists the segment after it (the break is named
  by that segment's sequence number). A playlist keeps listing the break for as long as its
  window holds the segment, and a reset on every such read would never let the new timeline be
  judged.
- **A jump the playlist does not signal is still growth.** Nothing tells it from a starve, and
  the existing test stays as it is.
- **A break a read cannot see is unknown, not absent.** The read that first lists the segments
  after the previous read's newest must show their breaks, and it cannot when some of them
  are no longer listed: reads refused or late for longer than the playlist's window, or an
  HLS delta update (`EXT-X-SKIP`, RFC 8216bis 4.4.5.2 and 6.2.5.1), which replaces the
  segments further than the Skip Boundary (at least 6 TD) from the end, `EXT-X-DISCONTINUITY`
  tags included, with a count. Nor can it show the jump into the oldest segment it lists when
  a break precedes it, since the segment before is gone. So the snapshot says from which
  segment its breaks are complete (`timeline_breaks_known_from`), and when a segment newer
  than the previous read's newest is older than that, a clock step there cannot be ruled out:
  the lags are dropped as after a signalled step, and the verdict says why. Reads that keep
  up never meet this, because the previous read's newest segment is still listed in full;
  our agent never asks for delta updates (`_HLS_skip`), but a stored URL can. Without it, a
  clock step back of 60 s during a minute of refused reads, skipped by the delta update or
  gone from a six-segment window by the first read after, kept the live edge down once the
  stream recovered (`crates/infra-media/tests/rules.rs`).
- **The other checks only judge what a read lists.** Declared gaps (`EXT-X-GAP`) and the
  cadence warn on segments the read shows and say nothing of the others, so unseen segments
  can hide or shorten an amber warning, never raise one or turn anything red. The live edge
  is placed by the latest `EXT-X-PROGRAM-DATE-TIME` the read lists and the durations after
  it, never across a skipped range; a delta update that lists no timestamp reads as having
  none, unknown.
- **Growth after a reset is measured from the new timeline's floor**, so a starve after a
  failover is still caught. In `origin_rules.rs` a half-speed starve 60 s after a signalled step
  back of 60 s fails the live edge 28 s after it begins, as the same starve does without the
  step.

Measured: through the real parser and state machine over the fake origin (4 s segments, RFC
reload pacing), a signalled step back of 60 s reads "measuring" 2 s after the step and a steady
warning 34 s after it, and is never down over the 700 s the unsignalled test runs (the
unsignalled step is still down 500 s after it). In the simulator
(`crates/domain/tests/properties.rs`, 20,000 cases each in release), a signalled step of up to
30 TD either way, or one within the margin, never took a healthy stream down at any cache TTL
up to 2.5 segments or reload cadence, and an encoder turning 0.85x to 0.97x at a signalled step
of up to 30 TD back or 2 TD ahead was caught within the slow-encoder bound counted from the
first read that could see the step, or the trend's minimum span after it when that is longer
(with 1 s segments a 0.85x starve outruns the 30 s span, pinned as
`a_starve_right_after_a_signalled_step_waits_for_the_trend`).

The price is the restart's: about 8 segdur (at least 30 s) of "measuring" after each signalled
step, while the stall and availability checks keep judging, and the growth evidence from before
it is dropped, so a stream whose playlist signals a jump more often than a slow fall behind
takes to show never has that fall caught by the live edge (the production rate and stall checks
still judge it). Rebasing the old lags by the jump instead of dropping them would keep that
evidence, but a failover's jump is a clock difference, not a change of latency, so the rebase
would be wrong there; it is not done.

Not ported: the MediaPackage active-input switch, which needs platform signals (Phase 8).

## Consequences

The rules are deterministic and replayable: a recorded session gives the same transitions
every time, which is what the conformance and property tests rely on. A stalled stream behind
a cache goes down after 4 TD (24 s at 6 s segments) rather than the console's 16 s; a single
failed read no longer pages. A frozen playlist is judged by the stall rule alone: the live
edge only counts growth that new segments show, so a freeze shorter than 4 TD no longer turns
red through the live edge either. A stream that fell behind stays down for up to the growth
window after its lag stops rising. A clock step or failover the playlist signals reads
"measuring" for about 8 segdur instead, as a restart does, and so does the first read after
missed reads or a delta update that cannot show whether one happened; one it does not signal
reads as falling behind for up to the growth window. Revisit a threshold when an incident
shows it too slow or too eager, and record the incident here.
