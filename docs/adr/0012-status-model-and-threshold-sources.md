# 0012. Judge streams with pure checks, four statuses and sourced thresholds

- Status: accepted
- Date: 2026-11-23
- Amended: 2026-11-24 (live edge growth measured against the playlist's staleness; a timeline
  break the playlist signals, with a timestamp jump, starts the live edge afresh, and so does a
  read that cannot show whether the timestamps jump before segments it lists first);
  2026-11-26 (an endpoint URL first read as a media playlist is read as its ladder once it
  serves one; a URL that reads as one rendition ends the failures it had while unknown; an
  agent that cannot probe an endpoint for now reports nothing for it); 2026-11-29 (the four
  statuses say what viewers can do; each check kind has a severity, the worst status its
  findings may cause; advisories, findings that never change the status; timestamps ahead and
  a steady high lag split out of the live edge; new checks for a short window, an inflated
  target duration and the breaches of the specification players tolerate); 2026-12-02 (the
  stall counted in a unit from the observed segment durations)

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

- An endpoint is `up`, `degraded`, `down` or `unknown`, and each says what viewers can do:
  `down`, viewers cannot watch; `degraded`, viewers can watch, but some are affected now or
  soon; `up`, no check that affects viewers finds anything; `unknown`, the monitor cannot see.
- Each check gives a verdict (ok, warn, fail, unknown), its own measurement, and each check
  kind has a severity (next section) that decides what a warn or a fail does to the endpoint.
  The reason is that of the first check, in a fixed priority order, whose result causes the
  status (unreachable, invalid, ended, stalled, rate, live edge, segments missing, segments
  slow, renditions missing, then the kinds that are advisories by default, which explain a
  status only when a probe profile promotes them: cadence, timestamps ahead, latency, window,
  target duration, segment over the target, spec breach). A new kind goes at the end, so no
  existing reason changes order.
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
  follows within about 15 s. A ladder longer than the agent reads
  (`STONEFLY_AGENT_MAX_RENDITIONS`, 64 by default) is reported as its first renditions only,
  with a specification warning that says how many were left out: those first ones are judged
  as the whole ladder, so the endpoint reads degraded while they play and goes down when every
  one of them fails. Listing the others unread would make down impossible for as long as the
  ladder stays that long.
- The agent learns what the endpoint's URL is from its answers. A URL whose first answer is a
  media playlist is read as the stream's only rendition. When it later answers with a
  multivariant playlist at two reads in a row (a packager that served one rendition while it
  built its ladder, a failover origin), it is read as that ladder from then on, and the second
  answer is the ladder's read: a healthy ladder never reads down for having once looked like a
  single rendition. Its own playlist from before, kept until it has not been read for two
  minutes, does not count among the renditions read, or its last good read would hold a ladder
  whose renditions all fail at degraded meanwhile. The first such answer alone is one failed
  read, which never warns, so a stream of one rendition whose origin once serves a ladder
  stays as it is. There is no way back: a ladder's URL that answers with a media playlist is
  an invalid multivariant playlist, down after 15 s and up again at its next good read. Read
  as one rendition instead, the server would keep the ladder's renditions listed and, once
  forgotten, unread, where down is impossible. Failed reads of the URL before the agent knows
  what it is (a stream not started yet) count as the multivariant playlist's; when the URL then
  reads as one rendition's own playlist and no ladder was ever read, the rendition's first good
  read after them ends them, as a good ladder read would, since that URL has no multivariant
  playlist to fail.
- An agent that cannot probe an endpoint for a reason of its own that may pass (its source
  resolver, or the service behind one, unavailable or too slow) reports nothing for it. That
  is no evidence about the stream, which may play, so the endpoint reads unknown once the
  staleness window passes, never down: a resolver outage must not page for every stream of
  its kind. The agent logs the reason when it first shows, counts each attempt
  (`stonefly_agent_sessions_unusable_total`) and asks again within 10 s; the protocol has no
  way yet to put that reason on the endpoint without feeding the checks. An assignment the
  agent can never probe as it stands (a format or source kind it lacks, a stored URL that does
  not parse, a credential it cannot use) is reported every 5 to 10 s as a failed read of the
  multivariant playlist, kind invalid, saying why, and the endpoint reads down with that
  reason, because it stays unprobed until someone changes it. The server's validation refuses
  those when an endpoint or auth profile is saved and assigns an endpoint only to agents that
  advertise its kinds, so only one saved before a rule was tightened (stored values are
  restored without being validated again) or an agent of another build gets there. A URL
  whose address the fetch policy refuses is not of either sort: addresses are judged at each
  request, since DNS changes and the allow and deny lists are the agents' own (ADR 0016), so
  it is saved, every request fails as blocked, and the endpoint reads down saying so; one
  saved before an agent's deny list grew reads down the same way from the agent's first
  request under the new list.
- A channel takes the worst known status of its endpoints, and is unknown only when all of
  them are.
- The endpoint is judged after every observation in a report, in time order, and each change
  carries the time of the observation that caused it. How an agent batches its reports never
  changes the transitions: a property test feeds one stream in reports of 0.5 to 3 s and of 10
  to 60 s and requires the same sequence of changes.
- Checks are pure functions of the observation history and the thresholds, with "now" passed
  in. A new check is a new `Check` implementation and a `CheckKind` with its default
  severity; the state machine does not change.

### Severity

Every check kind has a default severity, the worst status its findings may cause:

- **down**: a fail makes the endpoint down, a warn degraded (the rule before severities).
- **degraded**: a fail or a warn makes it degraded.
- **advisory**: a warn or a fail is an advisory. Advisories are facts worth knowing that do
  not hurt playback today (an offset of the wall clock, an inflated target duration, a breach
  of the specification players tolerate). An advisory never changes the status, its reason
  or its version, so the event stream and the status history behave as without it, and it
  never notifies. The stream page lists the active advisories apart from the checks, in a hue
  that is not a status colour, and each overview row counts them, a count only that nothing
  sorts or filters by.

| Default severity | Kinds |
|---|---|
| down | `manifest_unreachable`, `manifest_invalid`, `stream_ended`, `playlist_stalled`, `live_edge`, `segment_missing`, `segment_slow` |
| degraded | `production_rate`, `rendition_missing` (both only warn) |
| advisory | `cadence_irregular`, `timestamps_ahead`, `latency_high`, `window_short`, `target_duration_inflated`, `segment_exceeds_target`, `spec_breach` |

A check never knows its severity: it measures, and the state machine maps each result through
the severity it was judged with, which is stored with the result (state format 5, ADR 0015).
A result stored before severities existed reads with its kind's default. So a probe profile
can promote a kind (a customer who relies on wall-clock time makes `timestamps_ahead`
degraded) or demote one without the check changing; the overrides arrive with PR 2.0c. A
property test (`an_advisory_never_changes_a_simulated_streams_transitions` in
`crates/domain/tests/properties.rs`) feeds the same streams with and without the advisory kinds
and requires the same status, reason and sequence of changes. The advisories report what each
playlist's latest successful read showed, so none speaks for a playlist whose failed reads are
a warning themselves (two in a row, or a span over 15 s, as for failed reads below): the
failures are then the availability checks' to judge, and no advisory reports the older read
(those measuring a rendition's read show it unknown) until the playlist reads again. One
dropped request is no warning, so through it an advisory stands with its `since`. A ladder's
warnings follow the same rule, so a ladder over the agent's limit stays degraded through one
failed ladder read.

Advisories are the reason the live edge was split. Its two warnings are checks of their own:
`timestamps_ahead` (the newest segment ends more than 1 segdur ahead of the clock) and
`latency_high` (the lag held steady above 6 segdur; unknown while it grows, which is the live
edge's to judge, or while the playlist stands still, which is the stall's). They share the live
edge's lag reading and trend, so the three agree on when the lag can be judged and what
"steady" means, and a profile can promote either without promoting "falling behind". `live_edge` keeps only falling behind (fail) and
"measuring" (unknown).

The parser's warnings reach the server with their stable codes (ADR 0011), and each is judged
by exactly one check: `segment_exceeds_target` by the check of that name, the agent's
`ladder_truncated` (a ladder longer than the agent reads) by `manifest_invalid`, which warns
of it as before (degraded), and every other code, or a rendition's warning without one, by
`spec_breach`. `manifest_invalid` keeps the fatal failures and that one warning, so no breach
is reported twice. A ladder's warning without a code stays `manifest_invalid`'s (degraded), as
every ladder warning was before the codes, for compatibility with agents that send no codes:
they send the truncation warning that way, and a server upgraded before them must not read a
ladder they only partly watch as up.

### Thresholds and their sources

Every threshold is a field of `Thresholds`, can be overridden per endpoint, and is validated so
an override cannot make a check meaningless. TD is the target duration, segdur the segment
duration.

| Rule | Default | Source |
|---|---|---|
| Playlist not advancing | warn past the larger of 2.5 stall units and 1.5 TD, fail past 4 stall units (never before 1.5 TD), between successful reads. The stall unit is `min(TD, max(L, TD / 2))`, `L` the longest segment the read lists, and TD when the agent does not report `L` | playback monitor page; RFC 8216 6.2.1; ours (below) |
| Failed reads | warn after 2 in a row, fail when they span more than 15 s (first to latest failure); while the ladder lists renditions nobody read, every probed one failing is at most a warning | playback monitor page |
| Production rate | warn outside 0.4x to 2x of real time, over the last 2 min (4 TD when longer), counted between the reads that first listed each segment once they span 2 TD, and slow only if short over the shortest time in which the segments can have reached the copy read. A sequence going back warns for 2 min; a stale copy does not | egress.go, ours (below) |
| Live edge behind | fail above 3 segdur when it has grown more than staleness explains (next row) | egress.go, live-stream-health.py |
| Live edge growth | at two reads in a row that each list a new segment, the lag less the time since the latest read that listed the newest segment then known (once a stale copy has been read: since 2.5 TD before the read, the oldest a copy may be, whichever edge served it) exceeds the lowest lag of the last 150 TD (never less than the 2 min trend window) by more than 1 segdur plus 0.25 TD. Reads that list no new segment never count as growth, and a sequence restart starts the measurement afresh | ours (below) |
| Stale copy | a read whose newest segment trails the newest seen by at most 2.5 TD of segments, rounded up (3 at 4 s segments, at least 1), signals the same timeline breaks among the segments both describe, and places its newest segment where the reads did (within 0.25 TD, signalled jumps taken out) is a stale CDN copy, not a restart: it neither clears nor feeds the live edge, the production rate or the stall. Anything else that goes back is a restart. No copy is taken to be older than 2.5 TD | ours (below) |
| Live edge timeline break | a break the playlist signals (HLS `EXT-X-DISCONTINUITY`) across which the timestamps jump by more than 0.25 TD either way starts the measurement afresh, as a restart does, at the read that first lists the segment after it. A smaller or unknown jump, a break already listed, and a jump the playlist does not signal change nothing: the last is still growth. A read that lists new segments without showing whether the timestamps jump before them (missed reads moved the window past them, or an HLS delta update skipped them) starts it afresh too | ours, owner decision 2026-11-24 (below) |
| Live edge trend | judged at all (rather than "measuring") once the 2 min window holds 3 earlier samples spanning the larger of 30 s and 8 segdur. Past the stall warning (the stall check's, in stall units, with no new segment) the verdict names the stall and leaves it to `playlist_stalled`, never calling the lag steady | ours |
| Latency high | `latency_high` (advisory) warns when the lag is steady above 6 segdur; unknown while it grows or while the playlist stands still past the stall warning | egress.go, live-stream-health.py |
| Timestamps ahead | `timestamps_ahead` (advisory) warns when the newest segment ends more than 1 segdur ahead of the clock | egress.go |
| Agent clock | the live edge, latency high and timestamps ahead are not judged while the agent's clock is more than 1 s off the server's | ours |
| Segments | missing: warn on one, fail on two in a row; slow: a download taking 0.8 of the segment's duration or more warns, 1.0 or more fails, two samples in a row. A sample of the other kind ends either run | the NOC's Speed % (download time over segment duration) |
| Declared gaps | a segment the playlist declares as having no media (`EXT-X-GAP`) within 2 min of the newest warns | RFC 8216bis 4.4.4.7 |
| Cadence | `cadence_irregular` (advisory): segment durations spreading by 1 s or more warn, discontinuities excluded | egress.go |
| Window | `window_short` (advisory) warns when a live playlist lists less than `window_min_targets`, 3, target durations: the mean segment duration times the segments listed plus those a delta update skipped (`EXT-X-SKIP`). Unknown when the agent does not report skipped segments; an ended playlist may be of any length | RFC 8216 6.2.2 |
| Target duration inflated | `target_duration_inflated` (advisory) warns when the declared TD is at least `target_inflation_factor`, 1.5, times the longest segment listed and at least `target_inflation_min`, 2 s, more. Unknown when the agent does not report the longest segment | ours (below) |
| Segment over the target | `segment_exceeds_target` (advisory) warns on an `EXTINF` that rounds above the TD, the parser's warning of that code | RFC 8216 4.3.3.1 |
| Spec breaches | `spec_breach` (advisory) warns on every other breach the parser tolerates, and on a rendition's warning without a code | ADR 0011 |
| Ladder change | a rendition gone from the ladder for 5 min, timed per rendition, is accepted as removed | ours |

### Deliberate differences from the rules we port

`crates/domain/tests/conformance.rs` ports the `TestAssessEgress` cases and records these:

1. **Stall.** The console calls a sequence frozen over one 16 s pair of pulls red. A playlist
   behind a CDN cache can show no new segment for about two segments while healthy, so
   Stonefly uses the playback page's 2.5 and 4, counted in stall units (difference 7).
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
4. **Timestamps ahead.** The console calls timestamps more than a segment ahead of the clock
   amber. Stonefly calls it an advisory (`timestamps_ahead`): players time by the media
   timestamps, so viewers are not affected, while anything keyed to wall-clock time (clips,
   DVR by time, ad timing, latency metrics) shifts by the offset. A stream measured 7 to 8 s
   ahead, our clocks checked, played normally.
5. **Steady high lag.** The console calls a lag held steady above 6 segdur amber. Stonefly
   calls it an advisory (`latency_high`): viewers watch a constant delay, not a fault. The
   conformance "steady" case reads up with that advisory instead of degraded.
6. **Cadence.** The console calls a spread of segment durations of 1 s or more amber. Stonefly
   calls it an advisory (`cadence_irregular`), rule unchanged: ad cue splits cut segments on
   healthy streams (a 3.837 s segment then a 6.173 s one around a cue on a 6 s stream).
   Leaving cue-split segments out of the spread is left for later.
7. **Stall unit.** The playback page counts a stall in target durations. Stonefly counts it in
   the stall unit `min(TD, max(L, TD / 2))`, `L` the longest segment a read lists: warn past
   the larger of 2.5 units and 1.5 TD, fail past 4 units. On a stream whose TD is its segment
   duration nothing changes; on one declaring TD 12 over 6 s segments a stall goes down after
   24 s without a new segment instead of 48 ("Why the stall counts in observed segments").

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
growth rule's proof (the copy serving a read refreshed after the previous read that listed the
newest segment known) no longer holds. Which earlier read the same copy served depends on how
many edges there are and how DNS hands them out: two in turn served the read two before, three
in turn the read three before, and a resolver that spreads requests at random may not have
handed that edge out for many reads. What holds for any of them is how old a copy can be: no
edge serves a copy older than the stall tolerance, 2.5 TD (`Thresholds::copy_age_max_for`). A
cache that holds the playlist longer hides new segments for longer than `playlist_stalled`
tolerates behind one edge, and behind several it can trail a fresher copy by more than a
stale copy's reach and read as a restart. So once a stale copy has shown the copies out of
step, the copy that served a read refreshed after 2.5 TD before it, whichever edge it was and
however many there are, and a new segment's arrival is bounded by that. The flag stays for the
rendition's life: how an endpoint is delivered does not change with the encoder. Without a
bound beyond one cache's, 75 of 4,000 random healthy runs behind two edges went down after a
stale copy (pinned as `a_healthy_stream_behind_copies_out_of_step_stays_up` in
`properties.rs`).

The first version of this rule bounded the arrival by the read two back, which assumes two
edges read in turn (Codex review, round 1). Behind three or more, or two handed out at random,
the copy serving a read may have refreshed before that read, and its staleness then reads as
the origin falling behind. A property that checks every bound against the refresh of the copy
that actually served the read (`a_healthy_stream_behind_several_caches_never_goes_down_from_the_first_stale_copy`)
failed on its first case, three caches read in turn at RFC pacing; in the sweeps the read two
back took 2 of 65,466 healthy runs behind four edges down after a stale copy (pinned as
`a_healthy_stream_behind_four_copies_handed_out_at_random_stays_up`) and warned "slower than
real time" in none. The bounds measured, worst case at 4 s segments and 0.97x behind three,
four and six edges (60 random mixes of TTLs and phases each, in turn or shuffled, RFC reloads):

| Arrival bound once copies are out of step | Safe for | 3 edges | 4 edges | 6 edges |
|---|---|---|---|---|
| The read two back (the first version) | two edges in turn | 402 s | 408 s | 388 s |
| The read k back, given the true number of edges k (the reads cannot show it, and an estimate can only be larger) | edges in turn | 498 s | 636 s | never at 2, 4 or 6 s segments |
| The oldest a copy may be, 2.5 TD (chosen) | any number, in any order | 486 s | 504 s | 536 s |

Copy identity from server addresses was ruled out: anycast and load balancers put many caches
behind one address and one cache behind many. The HTTP `Age` header, once the agent carries it
(PR 1.5), dates each copy's refresh per read and replaces the tolerance in one place
(`copy_refreshed_after` in `history.rs`), for one edge or many.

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
not a stall". Past the stall warning (the stall check's) it now names the stall and leaves it to
`playlist_stalled`, and its steady verdicts no longer mention a stall either way.

Measured. Through the fake origin (4 s segments, a 6 s latency, reads alternating), an encoder
slowed to 0.85x fails the live edge 92 s after it slows behind edges of 4 and 10 s TTLs (40
steps back read as stale copies, none as a restart) and 108 s behind an uncached edge and one
of 10 s (52 steps back), against 38 s behind edges of 4 and 8 s that never step back; healthy
runs behind them over 5 minutes read no restart, warn no production rate and never go down. In
the simulator (`crates/domain/tests/edge_copies_sweep.rs`), healthy runs behind two edges
(11,178: segments of 1 to 10 s, each TTL 0 to 2.5 segments in steps of 0.5, three phase pairs,
two latencies, reads in turn or shuffled, RFC, jittered and fixed reloads at 0.49, 0.51, 0.98
and 1.02 times the stalest TTL), three edges (29,592, every mix of those TTLs) and four
(65,466), and 20,000 random ones behind each of two to six edges drawn as the properties draw
them, read no restart and never went down or warned of production after a stale copy. Seconds
from the encoder turning slow to down, the range over TTL mixes, phases and spreads (two edges:
the grid above; three, four and six: 60 random mixes each), RFC reloads; one edge is
unchanged:

| Segment | Encoder | One edge | Two edges | Three edges | Four edges | Six edges |
|---|---|---|---|---|---|---|
| 2 s | 0.85x | 20 to 43 | 20 to 59 | 21 to 59 | 23 to 59 | 23 to 59 |
| 2 s | 0.97x | 72 to 195 | 72 to 273 | 77 to 251 | 77 to 241 | 93 to 248 |
| 4 s | 0.85x | 36 to 86 | 36 to 122 | 38 to 112 | 34 to 116 | 46 to 118 |
| 4 s | 0.9x | 52 to 122 | 50 to 178 | 54 to 170 | 70 to 164 | 56 to 172 |
| 4 s | 0.95x | 92 to 238 | 90 to 318 | 90 to 314 | 86 to 316 | 112 to 314 |
| 4 s | 0.97x | 148 to 390 | 146 to 546 | 162 to 486 | 142 to 504 | 130 to 536 |
| 6 s | 0.85x | 60 to 129 | 51 to 189 | 63 to 168 | 69 to 177 | 75 to 177 |
| 6 s | 0.97x | 216 to 585 | 213 to 819 | 237 to 735 | 291 to 804 | 324 to 783 |

Behind edges out of step a starve is called later than with the read two back, by up to the
lag a copy's age can hide: 2.5 TD where the read two back allowed one or two reload intervals
(two edges at 4 s 0.85x: 122 s against 104 s; 0.97x: 546 s against 398 s; 6 s 0.97x: 819 s
against 591 s). Every run was still caught, 6 s 0.97x within the 900 s growth window.

What remains: until a read has served a stale copy, nothing in the
reads tells several copies from one, so the arrival bound is one cache's. Copies that happen
never to step back can then alias into growth, every case below before any stale copy, the
two-edge ones recovering at the next read:

| Edges | Grid runs down | Random runs down (of 20,000) |
|---|---|---|
| 2 | 6 of 11,178 (3.84 s segments, fixed reloads at about half the stalest TTL) | 6 (5 jittered reloads, 1 RFC) |
| 3 | 58 of 29,592 | 2 |
| 4 | 38 of 65,466; 36 warned "slower than real time" (1 and 2 s segments, edges in turn; at 1 s, 6 s into the run) | 4 |
| 5 | | 2 |
| 6 | | 2 |

Stonefly behaved the same before stale copies were told apart, since no read there steps back
(pinned as `two_copies_that_never_step_back_can_alias` in `properties.rs`). The choices:

- **A (chosen): the copy-age bound only once a stale copy has been seen.** One edge is as fast as
  before, and the residual above stays until the `Age` header tells each copy's age.
- **B: the copy-age bound from the first read.** Provably safe for any number of edges: none of
  the runs above went down or warned, nor any of 90,160 healthy runs behind one cache
  (`live_edge_sweep.rs`). But every stream behind one edge pays it: 4 s 0.85x worst 126 s
  instead of 86, 0.97x 594 s instead of 390, 6 s 0.97x 891 s instead of 585, 2 s 0.97x 297 s
  instead of 195; `TestAssessEgress` "growing" (30 to 45 s over the window, 39 s now) reads
  amber instead of red; and after a 24 s stall at 6 s segments the production rate no longer
  warns "slower than real time" (`stall_thresholds_are_strictly_above_their_factors`).
- **B2: the read two back from the first read, the copy-age bound once a stale copy has been
  seen.** None of the runs above went down or warned, but it is only proven for two edges in
  turn before a stale copy; one edge pays a reload interval: 4 s 0.85x 102 s, 0.97x 458 s, 6 s
  0.97x 687 s, 2 s 0.97x 229 s, and "growing" reads amber.

The owner chose A on 2026-11-25, with the measurements above in front of him: detection behind
a single edge stays as fast as before, and the rare brief false down behind out-of-step edges
before any stale copy is accepted until the agent reports the HTTP `Age` header, which replaces
the copy-age bound per read in `copy_refreshed_after` (history.rs). Paging (Phase 2) is
planned to wait a hold time before firing, which would absorb a down this short.

#### Why "far" for an inflated target duration

A declared TD far above the segments makes players and the probe time reloads and stall
tolerance by the TD, so a stall is seen later, and a player starting three TD from the end
sits further back. Seen: TD 12 on 6.000 s segments (ratio 2.0) on a stream whose playlist also
listed under 3 TD. Healthy streams seen: TD 6 on 6.006 s segments (0.97 against its 6.173 s cue
split), the fake origin's TD 4 on 4 s, and encoders that declare the segment duration plus one
(TD 7 on 6 s, 1.17). A factor of 1.5 sits between them, and the 2 s minimum keeps TD 3 on 2 s
segments quiet. Both are thresholds, validated like the rest (the factor above 1, the minimum
positive). The fake origin's `inflated_target` fault drives this check and `window_short`
through the real parser (`crates/testkit/tests/origin_rules.rs`).

#### Why the stall counts in observed segments

A stall counted in target durations is seen late on a stream whose TD is far above its
segments: TD 12 over 6 s segments went down after 48 s without a new segment. Per rendition,
from its freshest read, the stall unit is `u = min(TD, max(L, TD / 2))`, `L` the longest
segment the read lists (`Thresholds::stall_unit_for`); without `L` (an older agent) it is TD.
`playlist_stalled` warns past the larger of 2.5 u and 1.5 TD and fails past 4 u, still between
successful reads only. The 2.5 and 4 were chosen as "a cached playlist shows gaps of about two
segment durations", a statement in segments, so on a stream whose TD is its segment duration
nothing changes. Each bound:

- **Never above TD**: a segment may be as long as the TD, and the unit never exceeds what the
  rule tolerated before.
- **The longest segment, not the mean**: a cue that splits a segment (0.9 to 3.8 s pieces have
  been seen) never shortens the unit while a whole segment may still be due.
- **At least TD / 2**: RFC 8216 6.2.1 has a server make each new playlist version available no
  earlier than half a TD after the previous one, and reads cannot tell a packager that
  publishes each segment as it completes from one that publishes several at once. It costs
  nothing at TD 12 over 6 s.
- **The warning never before 1.5 TD**: the same clause lets a server take up to 1.5 TD
  between versions, so a compliant server can go that long without a new segment. 4 u is at
  least 2 TD, so the fail line clears it with the defaults; it is floored at 1.5 TD too, which
  binds only for lowered factors.

The live edge's "standing still" uses the same warning line, so the two checks agree on when a
stall has begun. Copy age, stale-copy reach, staleness, the rate horizon, the growth window and
the margin stay in TD: larger bounds there only widen what is taken for a stale copy or slow
growth detection, so the proofs above still hold. The copy age (2.5 TD) stays at least the
stall warning, since a unit is at most a TD.

Measured (`crates/domain/tests/stall_unit_sweep.rs`), each run judged by the unit and by the
TD rule from the same reads, 37,440 healthy runs: segments of 1 to 10 s, TD from the segment
rounded up to twice it, cache TTLs 0 to 2.5 segments, RFC, jittered and half-TD reloads.

| Packager publishes | Down by the stall, unit / TD | Degraded by the stall, unit / TD | Down by the live edge, both rules |
|---|---|---|---|
| each segment as it completes | 0 / 0 | 0 / 0 | 0 |
| in bursts a TD apart | 0 / 0 | 146 / 0 (TD 1.5 to 2 times the segment) | 134 |
| in bursts 1.5 TD apart | 458 / 0 (TD 1.5 to 2 times the segment, cache 0.70 TD or more) | 3,440 / 164 | 1,029 to 1,227 |

From a stall to down (RFC reloads, no cache to a 2-segment cache), unit against TD rule: TD 8
over 4 s, 16 to 28 s against 32 to 44 s; TD 12 over 6 s, 24 to 41 s against 48 to 65 s; TD 20
over 10 s, 40 to 69 s against 80 to 109 s; TD equal to the segment, the same. Through the fake
origin (`inflated_target` at 8 over 4 s segments, the real parser), down 16.5 to 24 s after the
stall over 16 stall moments, bounded by 28 s: first listed up to one 8 s reload late, 16 s, and
the unchanged reread that first passes the line. The E9 replay opens no incident on its 370
healthy sessions (3 degrade briefly, 2 under the TD rule) and exactly one on each of its 180
broken ones.

Where it costs. A packager publishing at the RFC's latest, 1.5 TD apart, that also declares a
TD of 1.5 to 2 segments and sits behind a cache of 0.7 TD or more, shows up to about 1.5 TD
plus the cache without a new segment, past 4 u (2 TD at the floor): the unit takes such a
stream down where the TD rule did not. The same publishers in bursts trip the live edge under
either rule (its staleness bound assumes the newest listed segment is at most one segment
older than the origin's live edge, which publication in bursts breaks), so they are not a
healthy envelope today; both are put to the owner with this amendment.

Not ported: the MediaPackage active-input switch, which needs platform signals (Phase 8).

## Consequences

The rules are deterministic and replayable: a recorded session gives the same transitions
every time, which is what the conformance and property tests rely on. Advisories make the
statuses mean what they say: a stream whose only findings are advisories is up, with the
advisories listed beside it, where before an irregular cadence, timestamps ahead or a steady
high lag made it degraded while viewers watched normally. The price is that an operator who
relied on those amber states must read the advisories, or promote the kind in a probe profile
(PR 2.0c). A stalled stream behind a cache goes down after 4 stall units (24 s at 6 s
segments, whatever target duration they declare) rather than the console's 16 s; a single
failed read no longer pages. A frozen playlist is judged by the stall rule alone: the live
edge only counts growth that new segments show, so a freeze shorter than 4 units no longer turns
red through the live edge either. A stream that fell behind stays down for up to the growth
window after its lag stops rising. A clock step or failover the playlist signals reads
"measuring" for about 8 segdur instead, as a restart does, and so does the first read after
missed reads or a delta update that cannot show whether one happened; one it does not signal
reads as falling behind for up to the growth window. A read that goes back to a copy of the
playlist an earlier read saw, as CDN edges out of step serve, is neither a restart nor
evidence of anything, and once one is seen growth is measured against the oldest a copy may be,
for any number of edges.
Revisit a threshold when an incident
shows it too slow or too eager, and record the incident here.
