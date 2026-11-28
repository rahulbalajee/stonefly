//! Schedules: when a channel is expected live, as windows in a time zone (D4 option 1).
//!
//! A window is one-off (two instants) or weekly (days of the week, a local start time and a
//! local length). Weekly windows follow the zone's wall clock across daylight saving changes: a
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
/// follow the zone's daylight saving rules as the database knows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleZone {
    zone: TimeZone,
    name: String,
}

impl ScheduleZone {
    /// The zone `raw` names in `db`, by its canonical name (`europe/london` is
    /// `Europe/London`).
    pub fn parse(raw: &str, db: &TimeZoneDatabase) -> Result<Self, ValidationError> {
        let zone = db.get(raw.trim()).map_err(|_| {
            ValidationError::new(
                "time_zone",
                "must be an IANA time zone name, for example Europe/London",
            )
        })?;
        Self::of(zone)
    }

    /// `zone`, if it is an IANA zone.
    pub fn of(zone: TimeZone) -> Result<Self, ValidationError> {
        let Some(name) = zone.iana_name().map(str::to_owned) else {
            return Err(ValidationError::new(
                "time_zone",
                "must be an IANA time zone name, not a fixed offset",
            ));
        };
        Ok(Self { zone, name })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn time_zone(&self) -> &TimeZone {
        &self.zone
    }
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

    /// The days, Monday first.
    pub fn iter(self) -> impl Iterator<Item = Weekday> {
        [
            Weekday::Monday,
            Weekday::Tuesday,
            Weekday::Wednesday,
            Weekday::Thursday,
            Weekday::Friday,
            Weekday::Saturday,
            Weekday::Sunday,
        ]
        .into_iter()
        .filter(move |day| self.contains(*day))
    }
}

fn bit(day: Weekday) -> u8 {
    1 << day.to_monday_zero_offset()
}

/// When a channel is expected live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Window {
    /// From `start` to `end`.
    Once { start: Timestamp, end: Timestamp },
    /// On each of `days`, from `start` local time for `length` of local time.
    Weekly {
        days: Weekdays,
        start: Time,
        length: SignedDuration,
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

    /// Errors name the window's own fields (`days`, `length`).
    pub fn weekly(
        days: Weekdays,
        start: Time,
        length: SignedDuration,
    ) -> Result<Self, ValidationError> {
        if days.is_empty() {
            return Err(ValidationError::new(
                "days",
                "must name at least one day of the week",
            ));
        }
        if !length.is_positive() || length > Self::MAX_WEEKLY {
            return Err(ValidationError::new(
                "length",
                "must be more than zero and at most 7 days",
            ));
        }
        Ok(Self::Weekly {
            days,
            start,
            length,
        })
    }

    /// How long the window is on paper: a weekly one over a daylight saving change is an hour
    /// shorter or longer in real time.
    pub fn nominal_length(&self) -> SignedDuration {
        match self {
            Self::Once { start, end } => end.duration_since(*start),
            Self::Weekly { length, .. } => *length,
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
    /// judges the stream for some time.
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
            .filter(|span| span.end > from && span.start < to)
            .collect()
    }

    /// The expectation at `at`.
    pub fn expectation_at(&self, at: Timestamp) -> Expectation {
        let horizon = after(at, LOOKAHEAD);
        let spans = self.merged(after(at, -LOOKBACK), horizon);
        let within = |instant: Timestamp| (instant < horizon).then_some(instant);
        if let Some(span) = spans.iter().find(|span| span.start <= at && at < span.end) {
            let judged_from = after(span.start, self.start_grace);
            let judged_until = after(span.end, -self.end_grace);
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
            .find(|span| span.end <= at)
            .map(|span| span.end);
        let until = spans
            .iter()
            .find(|span| span.start > at)
            .and_then(|span| within(span.start));
        Expectation::off(since, until)
    }

    /// Every occurrence of a window that reaches into `[from, to)`, merged where they overlap
    /// or touch, in time order.
    fn merged(&self, from: Timestamp, to: Timestamp) -> Vec<LiveSpan> {
        let mut occurrences: Vec<LiveSpan> = self
            .windows
            .iter()
            .flat_map(|window| self.occurrences(window, from, to))
            .filter(|span| span.end > from && span.start < to)
            .collect();
        occurrences.sort_by_key(|span| (span.start, span.end));
        let mut merged: Vec<LiveSpan> = Vec::with_capacity(occurrences.len());
        for span in occurrences {
            match merged.last_mut() {
                Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
                Some(_) | None => merged.push(span),
            }
        }
        merged
    }

    /// The occurrences of `window` that may reach into `[from, to)`.
    fn occurrences(&self, window: &Window, from: Timestamp, to: Timestamp) -> Vec<LiveSpan> {
        match window {
            Window::Once { start, end } => vec![LiveSpan {
                start: *start,
                end: *end,
            }],
            Window::Weekly {
                days,
                start,
                length,
            } => {
                let zone = self.zone.time_zone();
                // A weekly window lasts at most a week, so one starting a week and a day of
                // local dates before `from` is the earliest that can still reach it.
                let first = zone
                    .to_datetime(from)
                    .date()
                    .saturating_sub(SignedDuration::from_hours(8 * 24));
                let last = zone.to_datetime(to).date();
                let mut out = Vec::new();
                let mut date = first;
                while date <= last {
                    if days.contains(date.weekday()) {
                        out.extend(occurrence(zone, date.to_datetime(*start), *length));
                    }
                    let Ok(next) = date.tomorrow() else { break };
                    date = next;
                }
                out
            }
        }
    }
}

/// The occurrence of a weekly window starting at local `start` for `length` of local time.
/// A start in a gap takes the later instant and one in an overlap the earlier (RFC 5545's
/// "compatible"); an end in either takes the later, which keeps the stream expected live as
/// long as its local end allows. An end that lands on or before the start (a short window
/// starting in a gap) keeps the window's length in real time instead, so no occurrence
/// vanishes.
fn occurrence(zone: &TimeZone, start: DateTime, length: SignedDuration) -> Option<LiveSpan> {
    let begins = zone.to_ambiguous_timestamp(start).compatible().ok()?;
    let local_end = start.checked_add(length).ok()?;
    let ends = zone
        .to_ambiguous_timestamp(local_end)
        .later()
        .ok()
        .filter(|end| *end > begins)
        .unwrap_or_else(|| after(begins, length));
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
