# 0020. Say when a stream is expected live, beside its status, from schedules in a time zone

- Status: accepted
- Date: 2026-11-28

## Context

Many streams are live only for their broadcasts: a match, a weekly show, a church service. Off
air they are down, or answer 404, or end their playlist, and a monitor that pages on them pages
every night (exit check E3). The NOC also needs the opposite: a stream that should have started
at 20:00 and did not is the page that matters most (exit check E4). Broadcasts are planned on
the wall clock of a place, so a weekly window at 20:00 in London is 19:00 UTC in summer and
20:00 UTC in winter, and twice a year a local time is skipped or happens twice.

A stream's status (ADR 0012) says what the monitor saw, and it is shared by the console, the
API, history and the strips. Brightcove's job state (Phase 8) is another source of "should
this be live", with its own rules.

## Decision

**The expectation sits beside the status and never changes it** (D7 option 1). A channel's
status stays what the probe judged; its expectation is separate: `live` inside a window, `off`
outside, `always` without a schedule, with when it began, until when it holds, whether rules
judge the channel now, and its next boundary (`crates/domain/src/alerting/expectation.rs`). A
channel follows at most one source of expectation. Sources are a registry of kinds
(`ExpectationKind`, behind the `ExpectationSource` port): Phase 2 has `schedule`; Brightcove
job state is a later variant.

**Schedules are windows in an IANA zone** (D4 option 1, `crates/domain/src/alerting/
schedule.rs`). A schedule has a name, a time zone named by the IANA database (never a fixed
offset, so its windows follow the zone's rules, and never a zoneinfo entry that names no place:
`localtime` (the server's own zone), `posixrules` and `Factory`, which jiff lists as zones too,
or the database again under `posix/` and `right/`), 1 to 64 windows, a start grace (default
60 s) and an end grace (default 0), each at most an hour, together shorter than every window.
A window is one-off (a start and an end instant, at most 31 days) or weekly (days of the week,
a local start time and a local duration of at most 7 days). The zone database is passed in
(jiff's, ADR 0009); the domain reads none itself. A stored schedule keeps its zone's name and
is looked up again at each read (`ScheduleZone::restore`), without the checks a new one
passes: a later release may tighten them, or ship a database that names a zone differently,
and a stored schedule must still read. Only a name the database lacks altogether cannot be
read, which IANA's rule of never removing a name leaves to an image without the database.

**Weekly windows follow the wall clock.**

- A start inside a spring-forward gap takes the later instant, the first one that exists (RFC
  5545's rule, jiff's `compatible`); one inside a fall-back overlap takes the earlier, the first
  of the two.
- A window ends at its local end time, taking the later instant if that falls in a gap or an
  overlap, so a two-hour window across a change lasts one or three real hours, as the
  broadcast it describes does.
- A short window starting in a gap whose local end would land at or before its start keeps
  its duration in real time instead, so no occurrence vanishes.
- On an occurrence a spring-forward change makes no longer than its start and end graces
  together, both graces shrink in the proportion it lost: Sunday 00:00 in London for two
  hours, with an hour's start grace and half an hour's end grace, lasts one real hour on the
  day the clocks skip 01:00 to 02:00, and is judged from 00:30 to 00:45 UTC instead of never.
  Such an occurrence is judged for the same share of itself as on paper, so a stream that
  never starts that day still pages. An occurrence the graces still fit keeps them whole:
  Saturday 22:00 to Sunday 06:00 with ten minutes at each end lasts seven real hours that
  night, and a stream up nine minutes late is inside the grace the operator chose, as on any
  other night, since the change at 01:00 has nothing to do with a late start. Refusing such
  schedules instead would need the zone's largest forward shift added to the graces of every
  weekly window: an hour in most zones, which refuses every weekly window of an hour or less,
  and two hours in Antarctica/Troll; a database update can also change a zone's shifts after a
  schedule is saved, which a check at save time cannot see.
  A merged span takes the start grace of the occurrence that starts it and the end grace of
  the one that ends it, the smaller on a tie.
- Tested in Europe/London and America/New_York, around both changes of each.

**Windows that overlap or touch are one span**, and the graces apply at its edges: two back to
back shows are one stretch with one start grace, not a gap of judging between them.

**What alerting reads.** Inside a span, after the start grace and before the end grace, rules
judge the channel as usual. Anywhere else the channel is unjudged: every rule's hold ends, and
an incident still open resolves at once as `schedule_ended` (ADR 0018), so a stream outside its
schedule never pages, and a broadcast that ends its playlist after the scheduled end is quiet.

**A boundary acts with no status change.** The alerts loop keeps each scheduled channel's next
boundary (a span's start, the end of its start grace, the start of its end grace, its end) as a
due time. At a boundary it reads the channel's condition again under the new expectation, at the
boundary's instant. So a stream down since before its window opens its hold when the start
grace ends and pages at start plus grace plus `open_after`: a show at 20:00 London time with a
minute's grace pages a stream that never came up at 20:01:10 under "Stream down". One that
comes up within the grace never pages, and one outside its window never does.

**Bounded look ahead and behind.** An expectation looks 14 days ahead (`LOOKAHEAD`) for its
next change, reported as none beyond, and 8 days back (`LOOKBACK`) for the span it is in or the
one that ended last; weekly windows last at most a week, so nothing is missed. A channel with
no boundary within the look ahead is looked at again before it runs out (PR 2.3 keeps that due
time).

**Agents keep probing off schedule.** The start is seen at once, and the strips and history
stay true to what the stream did.

## Consequences

- Off-schedule streams are an expectation, not a fifth status, so the status model (ADR 0012),
  its counts and its history stay as they are. The console dims them ("Off schedule until
  <time>"), leaves them out of "Needs attention", and the overview gains an `off_schedule`
  count (PR 2.7b).
- A schedule's edit takes effect at the next judgement; the loop recomputes the channels that
  follow it.
- A zone whose rules change (a country dropping daylight saving) moves the schedule's future
  instants when the database is updated, which is what a wall-clock broadcast wants. The
  images carry the IANA database; an old one gives old rules.
- Brightcove job state as a source is a new `ExpectationKind` and adapter; how two sources for
  one channel would combine is decided then.
- Revisit if broadcasts need recurrence beyond weekly (monthly, exceptions, holidays): RFC 5545
  rules would be a new window kind.
