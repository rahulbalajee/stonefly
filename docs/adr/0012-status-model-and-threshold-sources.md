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
| Production rate | warn outside 0.4x to 2x of real time, over the last 2 min (4 TD when longer), counted between the reads that first listed each segment once they span 2 TD, and slow only if short over the shortest time in which the segments can have reached the copy read. A sequence going back warns for 2 min; a stale copy does not | egress.go, ours (below) |
| Live edge behind | fail above 3 segdur when it has grown more than staleness explains (next row); warn when steady above 6 segdur | egress.go, live-stream-health.py |
| Live edge growth | at two reads in a row that each list a new segment, the lag less the time since the latest read that listed the newest segment then known (once a stale copy has been read: or since the read two before, when earlier) exceeds the lowest lag of the last 150 TD (never less than the 2 min trend window) by more than 1 segdur plus 0.25 TD. Reads that list no new segment never count as growth, and a sequence restart starts the measurement afresh | ours (below) |
| Stale copy | a read whose newest segment trails the newest seen by at most 2.5 TD of segments, rounded up (3 at 4 s segments, at least 1), signals the same timeline breaks among the segments both describe, and places its newest segment where the reads did (within 0.25 TD, signalled jumps taken out) is a stale CDN copy, not a restart: it neither clears nor feeds the live edge, the production rate or the stall. Anything else that goes back is a restart | ours (below) |
| Live edge timeline break | a break the playlist signals (HLS `EXT-X-DISCONTINUITY`) across which the timestamps jump by more than 0.25 TD either way starts the measurement afresh, as a restart does, at the read that first lists the segment after it. A smaller or unknown jump, a break already listed, and a jump the playlist does not signal change nothing: the last is still growth. A read that lists new segments without showing whether the timestamps jump before them (missed reads moved the window past them, or an HLS delta update skipped them) starts it afresh too | ours, owner decision 2026-11-24 (below) |
| Live edge trend | judged at all (rather than "measuring") once the 2 min window holds 3 earlier samples spanning the larger of 30 s and 8 segdur. Past the stall warning (2.5 TD with no new segment) the verdict names the stall and leaves it to `playlist_stalled`, never calling the lag steady | ours |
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

#### Copies out of step behind several CDN edges

DNS round robin hands an agent a different CDN edge from one read to the next, and edges
refill their caches at different times, so a read can list an older newest segment than the
read before it. Stonefly read every such step back as an encoder restart. Through the real
fetcher and the fake origin (`crates/infra-http/tests/against_origin.rs`: two edges with 4 s
and 10 s TTLs over 4 s segments, reads alternating), a healthy stream warned "went back ...
encoder restart or failover", and an encoder slowed to 0.85x never went down: each step back
cleared the live edge's lags, which read "measuring" 60 s behind real time after 40 steps
back. In a sweep the live edge had not failed after 15 minutes in 11 of 24 runs with TTLs of 4
and 10 s, and in all 24 with 0 and 10 s.

A copy of the playlist as an earlier read saw it carries the evidence: it lists segments the
reads already saw, with the same timestamps. So a read that goes back is a **stale copy**
when all of these hold, and a restart or a failover otherwise:

- **It is at most 2.5 TD of segments behind, rounded up** (`Thresholds::stale_copy_reach_for`:
  3 at 4 s segments, 8 at 2 s segments under a 6 s target, at least 1). An edge refilling
  every `T` seconds serves a copy at most `T` older than a fresher one, so at most `T / segdur`
  segments behind, and an edge older than the stall tolerance (2.5 TD) is a fault that
  `playlist_stalled` reports even behind one edge. The playlist's window is no bound: it can
  hold hours of segments, and a restart usually renumbers from far below.
- **It signals the same timeline breaks** as the freshest read among the segments both
  describe: a failover announcing itself with a discontinuity where earlier reads listed none
  is not a copy of them.
- **Its newest segment sits where the reads placed it**: where a read that listed it as its
  newest said it started, or else where the next segment a read placed starts, less the
  segments between (each up to 1 TD long) and the jumps of the breaks signalled between, within
  the 0.25 TD the live edge measures through. A restart that re-uses recent numbers stamps them
  now, not then. A copy from before a signalled clock step fits once the step is taken out; one
  60 s off without a signal does not.

A stale copy is not a measurement of the stream: its lag is the copy's age, its newest segment
is not new, and it shows no production. So it neither clears nor feeds the live edge's lags,
the production rate's progress or the stall's clock; it only counts as a successful read.
Restarts and failovers are detected as before (every existing test and property holds).

Behind several copies a read can also come from another copy than the read before it, so the
growth rule's proof (a new segment reached the copy served after the previous read) no longer
holds: with two copies read in turn, the copy serving a read last served the read two before.
Once a stale copy has shown the copies out of step, a new segment's arrival is bounded by the
earlier of the latest read that listed the newest segment then known and the read two before.
The flag stays for the rendition's life: how an endpoint is delivered does not change with the
encoder. Without it, 75 of 4,000 random healthy runs behind two edges went down after a stale
copy (pinned as `a_healthy_stream_behind_copies_out_of_step_stays_up` in `properties.rs`).
Bounding by the read before the one that first listed the previous newest segment instead also
held, but called starves later (worst 4 s 0.85x: 148 s against 104 s).

The production rate had a startup flaw of the same kind: counted from the first read to the
latest, a healthy stream behind one cache of 1.5 TD (3.84 s segments, a 6 s TTL, read from 0.3 s
after a refill) warned "1 new segments in 10 s, expected about 2.6" 10 s in, because the first
read's copy was already old. It now counts between the reads that first listed each segment,
and calls a count slow only if it is short over the shortest time in which the segments can
have reached the copy read: after a read that did not list the latest, and by the end of the
read that first listed the earlier. The first read's copy may be any age, so it bounds
nothing. Counting between first listings alone still warned one read in that position (4 s
segments, a 7.96 s TTL, reads every 6 s: 1 segment in 12 s, pinned as
`a_segment_counted_from_the_reads_that_first_listed_it_is_not_slow_production`). A burst keeps
the reads' span: within the stall tolerance a copy's age cannot halve the span a count is due
over, and no test or property found otherwise. An encoder at 0.3x from the first read still
warns within a minute (`an_encoder_slow_from_the_first_read_still_warns_production_rate`).

And the live edge stops asserting what it cannot know: during a stall the lag rises only
because nothing new arrives, and the steady warning said "segments flow at the right rate,
not a stall". Past the stall warning (2.5 TD) it now names the stall and leaves it to
`playlist_stalled`, and its steady verdicts no longer mention a stall either way.

Measured. Through the fake origin (4 s segments, a 6 s latency, reads alternating), an encoder
slowed to 0.85x fails the live edge 68 s after it slows behind edges of 4 and 10 s TTLs (40
steps back read as stale copies, none as a restart) and 90 s behind an uncached edge and one of
10 s (52 steps back), against 38 s behind edges of 4 and 8 s that never step back; healthy
runs behind them over 5 minutes read no restart, warn no production rate and never go down. In
the simulator (`crates/domain/tests/edge_copies_sweep.rs`), 11,178 healthy runs behind two
edges (segments of 1 to 10 s, each TTL 0 to 2.5 segments in steps of 0.5, three phase pairs,
reads in turn or shuffled, RFC, jittered and fixed reloads at 0.49, 0.51, 0.98 and 1.02 times
the staler TTL) read no restart and warned no production rate; 20,000 random ones drawn as the
properties draw them likewise. Seconds from the encoder turning slow to down, the range over
TTL pairs, phases and spreads, RFC reloads; one edge is unchanged:

| Segment | Encoder | One edge | Two edges |
|---|---|---|---|
| 2 s | 0.85x | 20 to 43 | 20 to 52 |
| 2 s | 0.97x | 72 to 195 | 72 to 240 |
| 4 s | 0.85x | 36 to 86 | 36 to 104 |
| 4 s | 0.9x | 52 to 122 | 50 to 166 |
| 4 s | 0.95x | 92 to 238 | 90 to 254 |
| 4 s | 0.97x | 148 to 390 | 118 to 398 |
| 6 s | 0.85x | 60 to 129 | 51 to 156 |
| 6 s | 0.97x | 216 to 585 | 213 to 591 |

What remains, for the owner to weigh: until a read has served a stale copy, nothing in the
reads tells two copies from one, so the arrival bound is one cache's. Two edges whose copies
happen never to step back can then alias into growth: 6 of the 11,178 healthy runs went down
(all with 3.84 s segments, read at a fixed interval of about half the staler TTL), and 6 of
the 20,000 random ones (5 with jittered reloads, 1 with RFC reloads), every one before any
stale copy, recovering at the next read. Stonefly behaved the same before this change, since
no read there steps back (pinned as `two_copies_that_never_step_back_can_alias` in
`properties.rs`). Bounding every arrival by the
read two back closes it (none of either set went down) but costs every stream behind one edge
about a reload interval of lag before a starve is called: 4 s 0.85x worst 86 to 102 s, 0.97x
390 to 458 s, 6 s 0.97x 585 to 687 s; and `TestAssessEgress` "growing" (30 to 45 s over the
window, 39 s now) reads amber instead of red. The `Age` header would tell each copy's age and
remove the question; until then Stonefly keeps one edge as fast as before.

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
reads as falling behind for up to the growth window. A read that goes back to a copy of the
playlist an earlier read saw, as CDN edges out of step serve, is neither a restart nor
evidence of anything, and once one is seen growth is measured against the older bound above.
Revisit a threshold when an incident
shows it too slow or too eager, and record the incident here.
