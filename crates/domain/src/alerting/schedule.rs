//! Schedules: when a channel is expected live, as windows in a time zone (D4 option 1).
//!
//! A window is one-off (two instants) or weekly (days of the week, a local start time and a
//! local duration). Weekly windows follow the zone's wall clock across daylight saving changes: a
//! start inside a spring-forward gap takes the later instant (the first one that exists), one
//! inside a fall-back overlap the earlier (the first of the two), and the window ends at its
//! local end time, so a two-hour window over a change lasts one or three real hours, as the
//! broadcast it describes does. Windows that overlap or touch count as one span, and the graces
//! apply at its edges.
//!
//! Time zones come from the IANA database jiff reads (ADR 0009). Lookups take the database as
//! an argument, so the domain never reads one itself.

use jiff::civil::{DateTime, Time, Weekday};
use jiff::tz::{TimeZone, TimeZoneDatabase};
use jiff::{SignedDuration, Timestamp};

use super::{Expectation, LOOKAHEAD, LOOKBACK, ScheduleId};
use crate::identity::TenantId;
use crate::{ValidationError, ValidationErrors, Validator};

/// A schedule's name, 1 to 100 characters after trimming. Unique among a tenant's schedules,
/// ignoring case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScheduleName(String);

impl ScheduleName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        super::parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`]. Only repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A schedule's time zone: an IANA zone (`Europe/London`), never a fixed offset, so its windows
/// follow the zone's daylight saving rules as the database knows them, and never a zoneinfo
/// entry that names no place (`localtime`, `posixrules`, `Factory`, `posix/...`, `right/...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleZone {
    zone: TimeZone,
    name: String,
}

impl ScheduleZone {
    /// The longest name looked up: twice the longest IANA name.
    pub const MAX_NAME_LEN: usize = 64;

    /// The zone `raw` names in `db`, by its canonical name (`europe/london` is
    /// `Europe/London`).
    pub fn parse(raw: &str, db: &TimeZoneDatabase) -> Result<Self, ValidationError> {
        let refused = || {
            ValidationError::new(
                "time_zone",
                "must be an IANA time zone name, for example Europe/London",
            )
        };
        let name = raw.trim();
        // The name comes from the API, and the system database keeps a zone as a file under
        // its directory: nothing that could name another file, or flood the lookup, reaches it.
        if !well_formed(name) {
            return Err(refused());
        }
        Self::of(db.get(name).map_err(|_| refused())?)
    }

    /// `zone`, if it is an IANA zone that names a place.
    pub fn of(zone: TimeZone) -> Result<Self, ValidationError> {
        let Some(name) = zone.iana_name().map(str::to_owned) else {
            return Err(ValidationError::new(
                "time_zone",
                "must be an IANA time zone name, not a fixed offset",
            ));
        };
        if !names_a_place(&name) {
            return Err(ValidationError::new(
                "time_zone",
                "must be an IANA time zone name, for example Europe/London",
            ));
        }
        Ok(Self { zone, name })
    }

    /// A stored zone, under the name it was stored with, without the shape and place checks of
    /// [`Self::parse`]: a later release may tighten them, and a stored schedule must still
    /// read. Only repositories call this. Refused only when `db` has no zone by that name at
    /// all; IANA never removes a name (an old one stays as a link), so that takes an image
    /// whose database lacks it.
    pub fn restore(stored: String, db: &TimeZoneDatabase) -> Result<Self, ValidationError> {
        let zone = db.get(&stored).map_err(|_| {
            ValidationError::new("time_zone", "the zone database has no zone of this name")
        })?;
        Ok(Self { zone, name: stored })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn time_zone(&self) -> &TimeZone {
        &self.zone
    }
}

/// The shape of an IANA zone name: ASCII letters, digits, `_`, `+`, `-` and `/`, at most
/// [`ScheduleZone::MAX_NAME_LEN`] bytes, and no empty segment. `.` is outside the set, so no
/// segment is `.` or `..`.
fn well_formed(name: &str) -> bool {
    name.len() <= ScheduleZone::MAX_NAME_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'+' | b'-' | b'/'))
        && name.split('/').all(|segment| !segment.is_empty())
}

/// Entries of a system zoneinfo directory that read as zones but name no place: `localtime`
/// (the server's own zone, UTC in a container), `posixrules` (what POSIX `TZ` strings borrow
/// their rules from) and `Factory` (a placeholder with no local time). jiff lists them among
/// a database's zones too, so its list cannot tell them apart.
const NOT_PLACES: [&str; 3] = ["Factory", "localtime", "posixrules"];

/// Directories of a system zoneinfo directory that hold the database again: `posix/` as it
/// is, `right/` with leap seconds counted, which Unix time does not count. jiff skips both in
/// a directory it reads, but not under another case, and the lookup ignores case.
const NOT_PLACE_DIRS: [&str; 2] = ["posix", "right"];

/// Whether a zone's `name` names a place whose clock a broadcast follows. Lookups ignore
/// ASCII case, so these comparisons do too.
fn names_a_place(name: &str) -> bool {
    let dir = name.split_once('/').map_or("", |(dir, _)| dir);
    !NOT_PLACES
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(name))
        && !NOT_PLACE_DIRS
            .iter()
            .any(|copy| copy.eq_ignore_ascii_case(dir))
}

/// A set of days of the week.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Weekdays(u8);

impl Weekdays {
    pub fn new(days: impl IntoIterator<Item = Weekday>) -> Self {
        Self(days.into_iter().fold(0, |set, day| set | bit(day)))
    }

    pub fn contains(self, day: Weekday) -> bool {
        self.0 & bit(day) != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The lowercase English name of `day` (`monday`), as storage and audit entries write it.
    pub fn name(day: Weekday) -> &'static str {
        match day {
            Weekday::Monday => "monday",
            Weekday::Tuesday => "tuesday",
            Weekday::Wednesday => "wednesday",
            Weekday::Thursday => "thursday",
            Weekday::Friday => "friday",
            Weekday::Saturday => "saturday",
            Weekday::Sunday => "sunday",
        }
    }

    /// The day [`Self::name`] gives `name`, if any.
    pub fn day(name: &str) -> Option<Weekday> {
        ALL_DAYS.into_iter().find(|day| Self::name(*day) == name)
    }

    /// The days, Monday first.
    pub fn iter(self) -> impl Iterator<Item = Weekday> {
        ALL_DAYS.into_iter().filter(move |day| self.contains(*day))
    }
}

const ALL_DAYS: [Weekday; 7] = [
    Weekday::Monday,
    Weekday::Tuesday,
    Weekday::Wednesday,
    Weekday::Thursday,
    Weekday::Friday,
    Weekday::Saturday,
    Weekday::Sunday,
];

fn bit(day: Weekday) -> u8 {
    1 << day.to_monday_zero_offset()
}

/// When a channel is expected live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Window {
    /// From `start` to `end`.
    Once { start: Timestamp, end: Timestamp },
    /// On each of `days`, from `start` local time for `duration` of local time.
    Weekly {
        days: Weekdays,
        start: Time,
        duration: SignedDuration,
    },
}

impl Window {
    /// The longest a one-off window may be.
    pub const MAX_ONCE: SignedDuration = SignedDuration::from_hours(31 * 24);
    /// The longest a weekly window may be: a whole week, which is always live.
    pub const MAX_WEEKLY: SignedDuration = SignedDuration::from_hours(7 * 24);

    /// Errors name the window's own fields (`end`); the caller prefixes the window's place.
    pub fn once(start: Timestamp, end: Timestamp) -> Result<Self, ValidationError> {
        if end <= start {
            return Err(ValidationError::new("end", "must be after start"));
        }
        if end.duration_since(start) > Self::MAX_ONCE {
            return Err(ValidationError::new(
                "end",
                "must be at most 31 days after start",
            ));
        }
        Ok(Self::Once { start, end })
    }

    /// Errors name the window's own fields (`days`, `duration`).
    pub fn weekly(
        days: Weekdays,
        start: Time,
        duration: SignedDuration,
    ) -> Result<Self, ValidationError> {
        if days.is_empty() {
            return Err(ValidationError::new(
                "days",
                "must name at least one day of the week",
            ));
        }
        if !duration.is_positive() || duration > Self::MAX_WEEKLY {
            return Err(ValidationError::new(
                "duration",
                "must be more than zero and at most 7 days",
            ));
        }
        Ok(Self::Weekly {
            days,
            start,
            duration,
        })
    }

    /// How long the window is on paper: a weekly one over a daylight saving change is an hour
    /// shorter or longer in real time.
    pub fn nominal_length(&self) -> SignedDuration {
        match self {
            Self::Once { start, end } => end.duration_since(*start),
            Self::Weekly { duration, .. } => *duration,
        }
    }
}

/// A stretch of time the channel is expected live: one window's occurrence, or several that
/// overlap or touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSpan {
    pub start: Timestamp,
    pub end: Timestamp,
}

/// A live span with the graces at its edges: the schedule's, or less on an occurrence a
/// spring-forward change shortened (see [`ScheduleSpec::new`]).
#[derive(Debug, Clone, Copy)]
struct Graced {
    span: LiveSpan,
    start_grace: SignedDuration,
    end_grace: SignedDuration,
}

/// The part of a schedule that decides the expectation: zone, windows and graces, validated
/// together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSpec {
    zone: ScheduleZone,
    windows: Vec<Window>,
    start_grace: SignedDuration,
    end_grace: SignedDuration,
}

impl ScheduleSpec {
    pub const MAX_WINDOWS: usize = 64;
    /// The most either grace may be.
    pub const MAX_GRACE: SignedDuration = SignedDuration::from_hours(1);
    pub const DEFAULT_START_GRACE: SignedDuration = SignedDuration::from_secs(60);
    pub const DEFAULT_END_GRACE: SignedDuration = SignedDuration::ZERO;

    /// At least one window and at most [`Self::MAX_WINDOWS`]; each grace from zero to
    /// [`Self::MAX_GRACE`], and both together shorter than every window, so each window
    /// judges the stream for some time. A weekly occurrence that a spring-forward change makes
    /// no longer than both graces has them shrunk in the proportion it lost, so it is judged
    /// for the same share of itself as on paper and never for none of it; one they still fit
    /// keeps them whole. Refusing such windows instead would need the zone's largest shift (two
    /// hours in Antarctica/Troll) added to the graces, refusing every weekly window of an hour.
    pub fn new(
        zone: ScheduleZone,
        windows: Vec<Window>,
        start_grace: SignedDuration,
        end_grace: SignedDuration,
    ) -> Result<Self, ValidationErrors> {
        let mut v = Validator::default();
        if windows.is_empty() {
            v.push(ValidationError::new(
                "windows",
                "must hold at least one window; without a schedule a stream is always expected \
                 live",
            ));
        }
        if windows.len() > Self::MAX_WINDOWS {
            v.push(ValidationError::new(
                "windows",
                format!("at most {} windows per schedule", Self::MAX_WINDOWS),
            ));
        }
        for (field, grace) in [
            ("start_grace_seconds", start_grace),
            ("end_grace_seconds", end_grace),
        ] {
            if grace.is_negative() || grace > Self::MAX_GRACE {
                v.push(ValidationError::new(
                    field,
                    "must be from 0 to 3600 seconds",
                ));
            }
        }
        let graces = start_grace.saturating_add(end_grace);
        if let Some(index) = windows
            .iter()
            .position(|window| window.nominal_length() <= graces)
        {
            v.push(ValidationError::new(
                format!("windows[{index}]"),
                "must be longer than the start and end graces together",
            ));
        }
        v.finish(|| {
            Some(Self {
                zone,
                windows,
                start_grace,
                end_grace,
            })
        })
    }

    /// A stored spec, trusted as it passed [`Self::new`]. Only repositories call this.
    pub fn restore(
        zone: ScheduleZone,
        windows: Vec<Window>,
        start_grace: SignedDuration,
        end_grace: SignedDuration,
    ) -> Self {
        Self {
            zone,
            windows,
            start_grace,
            end_grace,
        }
    }

    pub fn zone(&self) -> &ScheduleZone {
        &self.zone
    }

    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    pub fn start_grace(&self) -> SignedDuration {
        self.start_grace
    }

    pub fn end_grace(&self) -> SignedDuration {
        self.end_grace
    }

    /// The live spans that reach into `[from, to)`, merged where they overlap or touch, in
    /// time order. A span is as long as its windows make it, as far as [`LOOKBACK`] before
    /// `from` and [`LOOKAHEAD`] after `to`, so one may start before `from` or end after `to`.
    /// What the schedule editor previews.
    pub fn spans(&self, from: Timestamp, to: Timestamp) -> Vec<LiveSpan> {
        self.merged(after(from, -LOOKBACK), after(to, LOOKAHEAD))
            .into_iter()
            .map(|graced| graced.span)
            .filter(|span| span.end > from && span.start < to)
            .collect()
    }

    /// The expectation at `at`.
    pub fn expectation_at(&self, at: Timestamp) -> Expectation {
        let horizon = after(at, LOOKAHEAD);
        let spans = self.merged(after(at, -LOOKBACK), horizon);
        let within = |instant: Timestamp| (instant < horizon).then_some(instant);
        if let Some(Graced {
            span,
            start_grace,
            end_grace,
        }) = spans
            .iter()
            .find(|graced| graced.span.start <= at && at < graced.span.end)
        {
            let judged_from = after(span.start, *start_grace);
            let judged_until = after(span.end, -*end_grace);
            let judged = judged_from <= at && at < judged_until;
            let next = [judged_from, judged_until, span.end]
                .into_iter()
                .find(|boundary| *boundary > at);
            return Expectation::live(
                Some(span.start),
                within(span.end),
                judged,
                next.and_then(within),
            );
        }
        let since = spans
            .iter()
            .rev()
            .find(|graced| graced.span.end <= at)
            .map(|graced| graced.span.end);
        let until = spans
            .iter()
            .find(|graced| graced.span.start > at)
            .and_then(|graced| within(graced.span.start));
        Expectation::off(since, until)
    }

    /// Every occurrence of a window that reaches into `[from, to)`, merged where they overlap
    /// or touch, in time order. A merged span takes the start grace of the occurrence that
    /// starts it and the end grace of the one that ends it, the smaller on a tie.
    fn merged(&self, from: Timestamp, to: Timestamp) -> Vec<Graced> {
        let mut occurrences: Vec<Graced> = self
            .windows
            .iter()
            .flat_map(|window| self.occurrences(window, from, to))
            .filter(|graced| graced.span.end > from && graced.span.start < to)
            .collect();
        occurrences.sort_by_key(|graced| (graced.span.start, graced.span.end));
        let mut merged: Vec<Graced> = Vec::with_capacity(occurrences.len());
        for next in occurrences {
            match merged.last_mut() {
                Some(last) if next.span.start <= last.span.end => {
                    if next.span.start == last.span.start {
                        last.start_grace = last.start_grace.min(next.start_grace);
                    }
                    if next.span.end > last.span.end {
                        last.span.end = next.span.end;
                        last.end_grace = next.end_grace;
                    } else if next.span.end == last.span.end {
                        last.end_grace = last.end_grace.min(next.end_grace);
                    }
                }
                Some(_) | None => merged.push(next),
            }
        }
        merged
    }

    /// The occurrences of `window` that may reach into `[from, to)`, each with its graces.
    fn occurrences(&self, window: &Window, from: Timestamp, to: Timestamp) -> Vec<Graced> {
        match window {
            Window::Once { start, end } => vec![Graced {
                span: LiveSpan {
                    start: *start,
                    end: *end,
                },
                start_grace: self.start_grace,
                end_grace: self.end_grace,
            }],
            Window::Weekly {
                days,
                start,
                duration,
            } => {
                let zone = self.zone.time_zone();
                // `from` already reaches a lookback behind any instant asked about, which a
                // weekly window (at most a week long) cannot span, so its local date is early
                // enough.
                let first = zone.to_datetime(from).date();
                let last = zone.to_datetime(to).date();
                let mut out = Vec::new();
                let mut date = first;
                while date <= last {
                    if days.contains(date.weekday()) {
                        out.extend(occurrence(zone, date.to_datetime(*start), *duration).map(
                            |span| {
                                let real = span.end.duration_since(span.start);
                                let (start_grace, end_grace) = self.graces_within(real, *duration);
                                Graced {
                                    span,
                                    start_grace,
                                    end_grace,
                                }
                            },
                        ));
                    }
                    let Ok(next) = date.tomorrow() else { break };
                    date = next;
                }
                out
            }
        }
    }

    /// The graces of a weekly occurrence that lasts `real` of its local `duration`: as
    /// configured while they fit in it, so a late start inside the configured grace is no
    /// outage on the night of a clock change either. A spring-forward change can make an
    /// occurrence no longer than both together; then both shrink by the share of `duration` it
    /// lasts, so it is judged for the same share of itself as on paper and never for none of
    /// it (the graces together are shorter than `duration`).
    fn graces_within(
        &self,
        real: SignedDuration,
        duration: SignedDuration,
    ) -> (SignedDuration, SignedDuration) {
        if self.start_grace.saturating_add(self.end_grace) < real {
            return (self.start_grace, self.end_grace);
        }
        (
            scaled(self.start_grace, real, duration),
            scaled(self.end_grace, real, duration),
        )
    }
}

/// `grace` times `real / duration`, whole if that does not fit in nanoseconds.
fn scaled(grace: SignedDuration, real: SignedDuration, duration: SignedDuration) -> SignedDuration {
    grace
        .as_nanos()
        .checked_mul(real.as_nanos())
        .and_then(|scaled| scaled.checked_div(duration.as_nanos()))
        .and_then(|nanos| i64::try_from(nanos).ok())
        .map_or(grace, SignedDuration::from_nanos)
}

/// The occurrence of a weekly window starting at local `start` for `duration` of local time.
/// A start in a gap takes the later instant and one in an overlap the earlier (RFC 5545's
/// "compatible"); an end in either takes the later, which keeps the stream expected live as
/// long as its local end allows. An end that lands on or before the start (a short window
/// starting in a gap) keeps the window's duration in real time instead, so no occurrence
/// vanishes.
fn occurrence(zone: &TimeZone, start: DateTime, duration: SignedDuration) -> Option<LiveSpan> {
    let begins = zone.to_ambiguous_timestamp(start).compatible().ok()?;
    let local_end = start.checked_add(duration).ok()?;
    let ends = zone
        .to_ambiguous_timestamp(local_end)
        .later()
        .ok()
        .filter(|end| *end > begins)
        .unwrap_or_else(|| after(begins, duration));
    Some(LiveSpan {
        start: begins,
        end: ends,
    })
}

/// `at + by`, saturating at either end of time.
fn after(at: Timestamp, by: SignedDuration) -> Timestamp {
    at.saturating_add(by).unwrap_or(if by.is_negative() {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}

/// Everything needed to create a schedule.
#[derive(Debug, Clone)]
pub struct NewSchedule {
    pub id: ScheduleId,
    pub tenant_id: TenantId,
    pub name: ScheduleName,
    pub spec: ScheduleSpec,
    pub now: Timestamp,
}

#[derive(Debug, Clone, Default)]
pub struct ScheduleChanges {
    pub name: Option<ScheduleName>,
    pub spec: Option<ScheduleSpec>,
}

#[derive(Debug, Clone)]
pub struct StoredSchedule {
    pub id: ScheduleId,
    pub tenant_id: TenantId,
    pub name: ScheduleName,
    pub spec: ScheduleSpec,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

/// A named schedule. A channel refers to at most one; none means always expected live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    id: ScheduleId,
    tenant_id: TenantId,
    name: ScheduleName,
    spec: ScheduleSpec,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl Schedule {
    pub fn new(new: NewSchedule) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            name: new.name,
            spec: new.spec,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored schedule. Only repositories call this.
    pub fn restore(stored: StoredSchedule) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            name: stored.name,
            spec: stored.spec,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The schedule after `changes`, one version later, or `None` when nothing would change.
    pub fn apply(&self, changes: ScheduleChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        if let Some(name) = changes.name {
            next.name = name;
        }
        if let Some(spec) = changes.spec {
            next.spec = spec;
        }
        (next != *self).then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    pub fn id(&self) -> ScheduleId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn name(&self) -> &ScheduleName {
        &self.name
    }

    pub fn spec(&self) -> &ScheduleSpec {
        &self.spec
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    pub fn version(&self) -> i64 {
        self.version
    }
}
