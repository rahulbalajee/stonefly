//! Schedules and expected state (ADR 0020): windows in a time zone across daylight saving
//! changes, the next boundary the alerts loop waits for, the start and end graces, and the
//! missed-start hold: a stream that misses its scheduled start pages once the start grace
//! passes, and one outside its window never does.
//!
//! Zones come from the system's IANA database, which jiff reads; both zones here change their
//! clocks twice a year on different dates (Europe/London on the last Sundays of March and
//! October at 01:00 UTC, America/New_York on the second Sunday of March and the first of
//! November at 02:00 local time).

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use jiff::civil::{Time, Weekday, time};
use jiff::tz::{TimeZone, db};
use jiff::{SignedDuration, Timestamp};
use stonefly_domain::alerting::{
    AlertState, ChannelFacts, Condition, Expectation, ExpectedState, Hold, IncidentId, LOOKAHEAD,
    LiveSpan, NewSchedule, Reading, Resolution, Schedule, ScheduleChanges, ScheduleId,
    ScheduleName, ScheduleSpec, ScheduleZone, StatusCondition, StoredSchedule, Transition, Truth,
    Unjudged, Weekdays, Window,
};
use stonefly_domain::identity::TenantId;
use stonefly_domain::probe::Status;
use uuid::Uuid;

fn ts(raw: &str) -> Timestamp {
    raw.parse().unwrap()
}

fn zone(name: &str) -> ScheduleZone {
    ScheduleZone::parse(name, db()).unwrap()
}

fn secs(seconds: i64) -> SignedDuration {
    SignedDuration::from_secs(seconds)
}

fn hours(hours: i64) -> SignedDuration {
    SignedDuration::from_hours(hours)
}

fn weekly(days: &[Weekday], start: Time, duration: SignedDuration) -> Window {
    Window::weekly(Weekdays::new(days.iter().copied()), start, duration).unwrap()
}

fn spec(zone_name: &str, windows: Vec<Window>, start_grace: i64, end_grace: i64) -> ScheduleSpec {
    ScheduleSpec::new(zone(zone_name), windows, secs(start_grace), secs(end_grace)).unwrap()
}

const WORKDAYS: [Weekday; 5] = [
    Weekday::Monday,
    Weekday::Tuesday,
    Weekday::Wednesday,
    Weekday::Thursday,
    Weekday::Friday,
];

/// The single live span of `spec` that holds `at`.
fn span_at(spec: &ScheduleSpec, at: Timestamp) -> LiveSpan {
    let spans: Vec<_> = spec
        .spans(at, at.checked_add(secs(1)).unwrap())
        .into_iter()
        .filter(|span| span.start <= at && at < span.end)
        .collect();
    assert_eq!(spans.len(), 1, "{spans:?}");
    spans[0]
}

// --- zones, windows and validation -------------------------------------------------------------

#[test]
fn a_zone_is_an_iana_name_by_its_canonical_spelling() {
    assert_eq!(zone("europe/london").name(), "Europe/London");
    assert_eq!(zone(" America/New_York ").name(), "America/New_York");
    let error = ScheduleZone::parse("Mars/Olympus_Mons", db()).unwrap_err();
    assert_eq!(error.field, "time_zone");
    let fixed = TimeZone::fixed(jiff::tz::offset(-5));
    assert!(
        ScheduleZone::of(fixed)
            .unwrap_err()
            .reason
            .contains("not a fixed offset")
    );
    assert_eq!(zone("UTC").name(), "UTC");
}

#[test]
fn a_zone_name_is_checked_before_the_database_reads_it() {
    // The name comes from the API; with the system database it maps to a file under the
    // zoneinfo directory, so nothing that could walk out of it reaches the lookup.
    let long = "A".repeat(10 * 1024);
    let longest_allowed = format!("Europe/{}", "x".repeat(57));
    for hostile in [
        "../../etc/passwd",
        "/etc/localtime",
        "Europe/London\0",
        long.as_str(),
        "",
        "Europe//London",
        "Europe/",
        "Europe/./London",
        "Europe/../Europe/London",
        "Europe\\London",
        "Europe/London;",
        &format!("{longest_allowed}x"),
    ] {
        let shown = hostile.chars().take(40).collect::<String>();
        let error = ScheduleZone::parse(hostile, db()).map(|zone| zone.name().to_owned());
        assert!(
            error
                .as_ref()
                .is_err_and(|error| error.field == "time_zone"),
            "{shown:?} ({} bytes): {error:?}",
            hostile.len()
        );
    }
    assert_eq!(longest_allowed.len(), 64);
    for fine in [
        "Etc/GMT+5",
        "America/Port-au-Prince",
        "America/Argentina/Buenos_Aires",
    ] {
        assert_eq!(zone(fine).name(), fine);
    }
}

#[test]
fn a_zone_name_out_of_shape_is_refused_even_where_the_database_has_it() {
    // jiff's own lookup refuses the names above already. This database holds a zone under
    // each of these names, so only the check before the lookup refuses them.
    let dir = std::env::temp_dir().join(format!("stonefly-zones-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let london = std::path::Path::new("/usr/share/zoneinfo/Europe/London");
    let long = "L".repeat(65);
    let names = ["Good_Zone", "Bad.Zone", "Bad Zone", long.as_str()];
    for name in names {
        std::fs::copy(london, dir.join(name)).unwrap();
    }
    let local = jiff::tz::TimeZoneDatabase::from_dir(&dir).unwrap();
    let parsed: Vec<bool> = names
        .iter()
        .map(|name| ScheduleZone::parse(name, &local).is_ok())
        .collect();
    let known = names.map(|name| local.get(name).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(known, [true; 4], "the database has each of them");
    assert_eq!(parsed, [true, false, false, false]);
}

#[test]
fn a_zoneinfo_entry_that_is_no_time_zone_is_refused() {
    // A system zoneinfo directory also holds `localtime` (the server's own zone, UTC in a
    // container), `posixrules`, `Factory`, and the database again under `posix/` and `right/`;
    // jiff answers `Etc/Unknown` from any database, with no IANA name. Each reads as a zone,
    // and none is a place whose clock a broadcast follows. This database holds each of them,
    // in either case.
    let dir = std::env::temp_dir().join(format!("stonefly-not-zones-{}", std::process::id()));
    let london = std::path::Path::new("/usr/share/zoneinfo/Europe/London");
    let files = [
        "Good_Zone",
        "localtime",
        "posixrules",
        "FACTORY",
        "POSIX/Europe/London",
        "Right/Europe/London",
    ];
    for file in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(london, path).unwrap();
    }
    let local = jiff::tz::TimeZoneDatabase::from_dir(&dir).unwrap();
    let names = [
        "Good_Zone",
        "localtime",
        "LOCALTIME",
        "posixrules",
        "Factory",
        "factory",
        "posix/Europe/London",
        "right/Europe/London",
        "Etc/Unknown",
    ];
    let known = names.map(|name| local.get(name).is_ok());
    let parsed = names.map(|name| {
        ScheduleZone::parse(name, &local)
            .map(|zone| zone.name().to_owned())
            .map_err(|error| error.field.into_owned())
    });
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(known, [true; 9], "the database has each of them");
    assert_eq!(parsed[0], Ok("Good_Zone".to_owned()));
    for (name, parsed) in names.iter().zip(&parsed).skip(1) {
        assert_eq!(parsed, &Err("time_zone".to_owned()), "{name}");
    }
    // The same names in the system database, where it has them, and jiff's unknown zone
    // however it is made.
    for name in &names[1..] {
        assert!(ScheduleZone::parse(name, db()).is_err(), "{name}");
    }
    assert!(ScheduleZone::of(TimeZone::unknown()).is_err());
}

#[test]
fn a_stored_zone_is_restored_without_the_checks_a_new_one_passes() {
    // A schedule stored under one image is read under the next, whose zone database or name
    // rules may differ: a name the checks of today refuse (out of shape, or no place) still
    // reads, under the name it was stored with, and judges by the zone the database holds.
    let dir = std::env::temp_dir().join(format!("stonefly-restore-{}", std::process::id()));
    let london = std::path::Path::new("/usr/share/zoneinfo/Europe/London");
    let files = ["Old.Zone", "localtime", "Europe/London"];
    for file in files {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::copy(london, path).unwrap();
    }
    let local = jiff::tz::TimeZoneDatabase::from_dir(&dir).unwrap();
    let parsed = files.map(|name| ScheduleZone::parse(name, &local).is_ok());
    let restored = files.map(|name| {
        ScheduleZone::restore(name.to_owned(), &local).map(|zone| zone.name().to_owned())
    });
    let missing = ScheduleZone::restore("Gone/Zone".to_owned(), &local).map(|_| ());
    let summer = ts("2026-07-01T12:00:00Z");
    let offset = ScheduleZone::restore("Old.Zone".to_owned(), &local)
        .unwrap()
        .time_zone()
        .to_offset(summer);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        parsed,
        [false, false, true],
        "today's checks refuse the first two"
    );
    assert_eq!(
        restored,
        files.map(|name| Ok(name.to_owned())),
        "each reads, under its stored name"
    );
    assert_eq!(offset, jiff::tz::offset(1), "London's summer time");
    // Only a name the database lacks altogether cannot be read.
    assert_eq!(missing.unwrap_err().field, "time_zone");
}

#[test]
fn windows_are_checked() {
    let start = ts("2026-12-01T20:00:00Z");
    assert!(Window::once(start, start.checked_add(hours(2)).unwrap()).is_ok());
    assert_eq!(Window::once(start, start).unwrap_err().field, "end");
    assert!(
        Window::once(start, start.checked_add(hours(31 * 24 + 1)).unwrap())
            .unwrap_err()
            .reason
            .contains("31 days")
    );
    assert_eq!(
        Window::weekly(Weekdays::default(), time(20, 0, 0, 0), hours(1))
            .unwrap_err()
            .field,
        "days"
    );
    for bad in [SignedDuration::ZERO, secs(-1), hours(7 * 24 + 1)] {
        let days = Weekdays::new([Weekday::Monday]);
        assert_eq!(
            Window::weekly(days, time(20, 0, 0, 0), bad)
                .unwrap_err()
                .field,
            "duration"
        );
    }
    assert!(
        Window::weekly(
            Weekdays::new([Weekday::Sunday]),
            time(0, 0, 0, 0),
            hours(168)
        )
        .is_ok()
    );
    let days = Weekdays::new([Weekday::Sunday, Weekday::Monday, Weekday::Sunday]);
    assert_eq!(
        days.iter().collect::<Vec<_>>(),
        [Weekday::Monday, Weekday::Sunday]
    );
    assert!(!days.contains(Weekday::Friday));
}

#[test]
fn a_spec_needs_a_window_and_graces_shorter_than_each() {
    let london = || zone("Europe/London");
    let hour = || weekly(&[Weekday::Monday], time(9, 0, 0, 0), hours(1));
    let fields = |result: Result<ScheduleSpec, stonefly_domain::ValidationErrors>| -> Vec<String> {
        result
            .unwrap_err()
            .as_slice()
            .iter()
            .map(|error| error.field.to_string())
            .collect()
    };
    assert_eq!(
        fields(ScheduleSpec::new(london(), vec![], secs(60), secs(0))),
        ["windows"]
    );
    assert_eq!(
        fields(ScheduleSpec::new(
            london(),
            (0..65).map(|_| hour()).collect(),
            secs(60),
            secs(0)
        )),
        ["windows"]
    );
    assert_eq!(
        fields(ScheduleSpec::new(
            london(),
            vec![hour()],
            secs(-1),
            secs(3601)
        )),
        ["start_grace_seconds", "end_grace_seconds", "windows[0]"]
    );
    assert_eq!(
        fields(ScheduleSpec::new(
            london(),
            vec![hour()],
            secs(1800),
            secs(1800)
        )),
        ["windows[0]"]
    );
    let ok = ScheduleSpec::new(london(), vec![hour()], secs(1800), secs(1799)).unwrap();
    assert_eq!(ok.start_grace(), secs(1800));
    assert_eq!(ok.end_grace(), secs(1799));
    assert_eq!(ok.zone().name(), "Europe/London");
    assert_eq!(ok.windows(), [hour()]);
    assert_eq!(ScheduleSpec::DEFAULT_START_GRACE, secs(60));
    assert_eq!(ScheduleSpec::DEFAULT_END_GRACE, SignedDuration::ZERO);
}

#[test]
fn a_schedule_update_moves_the_version_only_when_something_changes() {
    let schedule = Schedule::new(NewSchedule {
        id: ScheduleId::from_uuid(Uuid::from_u128(1)),
        tenant_id: TenantId::from_uuid(Uuid::from_u128(2)),
        name: ScheduleName::parse("Weekday shows").unwrap(),
        spec: spec(
            "Europe/London",
            vec![weekly(&WORKDAYS, time(9, 0, 0, 0), hours(8))],
            60,
            0,
        ),
        now: ts("2026-12-01T00:00:00Z"),
    });
    assert!(
        schedule
            .apply(ScheduleChanges::default(), ts("2026-12-02T00:00:00Z"))
            .is_none()
    );
    let next = schedule
        .apply(
            ScheduleChanges {
                name: Some(ScheduleName::parse("Late shows").unwrap()),
                spec: Some(spec(
                    "America/New_York",
                    vec![weekly(&WORKDAYS, time(21, 0, 0, 0), hours(2))],
                    0,
                    0,
                )),
            },
            ts("2026-12-02T00:00:00Z"),
        )
        .unwrap();
    assert_eq!(next.version(), 2);
    assert_eq!(next.spec().zone().name(), "America/New_York");
    assert_eq!(next.name().as_str(), "Late shows");
    let restored = Schedule::restore(StoredSchedule {
        id: next.id(),
        tenant_id: next.tenant_id(),
        name: next.name().clone(),
        spec: next.spec().clone(),
        created_at: next.created_at(),
        updated_at: next.updated_at(),
        version: next.version(),
    });
    assert_eq!(restored, next);
    assert!(ScheduleName::parse("").is_err());
}

// --- expectation and next boundaries -----------------------------------------------------------

#[test]
fn without_a_schedule_a_channel_is_always_live_and_judged() {
    let always = Expectation::ALWAYS;
    assert_eq!(always.state(), ExpectedState::Always);
    assert!(always.judged());
    assert_eq!(always.next_boundary(), None);
    assert_eq!(always.reading(Truth::True), Reading::True);
    assert_eq!(always.reading(Truth::Unknown), Reading::Unknown);
}

#[test]
fn a_weekday_schedule_walks_its_boundaries() {
    // Monday to Friday from 09:00 London time for eight hours, a minute's start grace. December,
    // so London is on UTC.
    let spec = spec(
        "Europe/London",
        vec![weekly(&WORKDAYS, time(9, 0, 0, 0), hours(8))],
        60,
        0,
    );
    let monday_early = spec.expectation_at(ts("2026-12-07T08:00:00Z"));
    assert_eq!(monday_early.state(), ExpectedState::Off);
    assert!(!monday_early.judged());
    assert_eq!(
        monday_early.since(),
        Some(ts("2026-12-04T17:00:00Z")),
        "Friday's end"
    );
    assert_eq!(monday_early.until(), Some(ts("2026-12-07T09:00:00Z")));
    assert_eq!(
        monday_early.next_boundary(),
        Some(ts("2026-12-07T09:00:00Z"))
    );
    assert_eq!(
        monday_early.reading(Truth::True),
        Reading::Unjudged(Unjudged::OffSchedule)
    );

    let start = spec.expectation_at(ts("2026-12-07T09:00:00Z"));
    assert_eq!(start.state(), ExpectedState::Live);
    assert!(!start.judged(), "inside the start grace");
    assert_eq!(start.since(), Some(ts("2026-12-07T09:00:00Z")));
    assert_eq!(start.until(), Some(ts("2026-12-07T17:00:00Z")));
    assert_eq!(start.next_boundary(), Some(ts("2026-12-07T09:01:00Z")));

    let judged = spec.expectation_at(ts("2026-12-07T09:01:00Z"));
    assert!(judged.judged());
    assert_eq!(judged.next_boundary(), Some(ts("2026-12-07T17:00:00Z")));
    assert_eq!(judged.reading(Truth::True), Reading::True);

    let evening = spec.expectation_at(ts("2026-12-07T17:00:00Z"));
    assert_eq!(evening.state(), ExpectedState::Off);
    assert_eq!(evening.until(), Some(ts("2026-12-08T09:00:00Z")));

    let weekend = spec.expectation_at(ts("2026-12-05T12:00:00Z"));
    assert_eq!(weekend.state(), ExpectedState::Off);
    assert_eq!(
        weekend.until(),
        Some(ts("2026-12-07T09:00:00Z")),
        "Saturday waits for Monday"
    );
}

#[test]
fn the_end_grace_stops_judging_before_the_window_ends() {
    let spec = spec(
        "Europe/London",
        vec![weekly(&WORKDAYS, time(9, 0, 0, 0), hours(8))],
        0,
        120,
    );
    let before = spec.expectation_at(ts("2026-12-07T16:57:59Z"));
    assert!(before.judged());
    assert_eq!(before.next_boundary(), Some(ts("2026-12-07T16:58:00Z")));
    let grace = spec.expectation_at(ts("2026-12-07T16:58:00Z"));
    assert_eq!(grace.state(), ExpectedState::Live);
    assert!(!grace.judged());
    assert_eq!(grace.next_boundary(), Some(ts("2026-12-07T17:00:00Z")));
    let start = spec.expectation_at(ts("2026-12-07T09:00:00Z"));
    assert!(start.judged(), "no start grace");
}

#[test]
fn windows_that_overlap_or_touch_are_one_span_with_graces_at_its_edges() {
    // A weekday show and a one-off overrun that starts as it ends: one span to 18:00, judged
    // straight through 17:00, the start grace only at 09:00.
    let overrun = Window::once(ts("2026-12-07T17:00:00Z"), ts("2026-12-07T18:00:00Z")).unwrap();
    let late = Window::once(ts("2026-12-07T17:30:00Z"), ts("2026-12-07T19:00:00Z")).unwrap();
    let spec = spec(
        "Europe/London",
        vec![weekly(&WORKDAYS, time(9, 0, 0, 0), hours(8)), overrun, late],
        60,
        0,
    );
    let at_five = spec.expectation_at(ts("2026-12-07T17:00:00Z"));
    assert_eq!(at_five.state(), ExpectedState::Live);
    assert!(at_five.judged());
    assert_eq!(at_five.since(), Some(ts("2026-12-07T09:00:00Z")));
    assert_eq!(at_five.until(), Some(ts("2026-12-07T19:00:00Z")));
    assert_eq!(at_five.next_boundary(), Some(ts("2026-12-07T19:00:00Z")));
    assert_eq!(
        span_at(&spec, ts("2026-12-07T18:30:00Z")),
        LiveSpan {
            start: ts("2026-12-07T09:00:00Z"),
            end: ts("2026-12-07T19:00:00Z")
        }
    );
    // A weekly window over midnight joins the next day's into one span.
    let nightly = self::spec(
        "Europe/London",
        vec![weekly(
            &[Weekday::Monday, Weekday::Tuesday],
            time(22, 0, 0, 0),
            hours(26),
        )],
        60,
        0,
    );
    assert_eq!(
        span_at(&nightly, ts("2026-12-08T23:00:00Z")),
        LiveSpan {
            start: ts("2026-12-07T22:00:00Z"),
            end: ts("2026-12-10T00:00:00Z")
        }
    );
}

#[test]
fn spans_preview_the_windows_in_a_range() {
    let spec = spec(
        "Europe/London",
        vec![weekly(&WORKDAYS, time(9, 0, 0, 0), hours(8))],
        60,
        0,
    );
    let spans = spec.spans(ts("2026-12-04T12:00:00Z"), ts("2026-12-08T10:00:00Z"));
    assert_eq!(
        spans,
        [
            LiveSpan {
                start: ts("2026-12-04T09:00:00Z"),
                end: ts("2026-12-04T17:00:00Z")
            },
            LiveSpan {
                start: ts("2026-12-07T09:00:00Z"),
                end: ts("2026-12-07T17:00:00Z")
            },
            LiveSpan {
                start: ts("2026-12-08T09:00:00Z"),
                end: ts("2026-12-08T17:00:00Z")
            },
        ]
    );
}

#[test]
fn a_change_beyond_the_lookahead_reads_as_none() {
    let far = ts("2026-12-01T00:00:00Z")
        .checked_add(LOOKAHEAD)
        .unwrap()
        .checked_add(hours(1))
        .unwrap();
    let spec = spec(
        "Europe/London",
        vec![Window::once(far, far.checked_add(hours(1)).unwrap()).unwrap()],
        60,
        0,
    );
    let off = spec.expectation_at(ts("2026-12-01T00:00:00Z"));
    assert_eq!(off.state(), ExpectedState::Off);
    assert_eq!(
        (off.since(), off.until(), off.next_boundary()),
        (None, None, None)
    );
    // Every day for a whole day: live for as far as the schedule looks.
    let always = self::spec(
        "Europe/London",
        vec![weekly(
            &[
                Weekday::Monday,
                Weekday::Tuesday,
                Weekday::Wednesday,
                Weekday::Thursday,
                Weekday::Friday,
                Weekday::Saturday,
                Weekday::Sunday,
            ],
            time(0, 0, 0, 0),
            hours(24),
        )],
        60,
        0,
    );
    let live = always.expectation_at(ts("2026-12-01T12:00:00Z"));
    assert_eq!(live.state(), ExpectedState::Live);
    assert!(live.judged());
    assert_eq!((live.until(), live.next_boundary()), (None, None));
}

// --- daylight saving ---------------------------------------------------------------------------

#[test]
fn a_start_inside_a_spring_forward_gap_takes_the_later_instant() {
    // London, 2026-03-29: 01:00 GMT jumps to 02:00 BST, so 01:30 never happens. A window from
    // 01:30 starts at the first instant after the gap that reads 01:30 on the old clock:
    // 02:30 BST. Its local end, 02:30, is then no later than its start, so it keeps its duration.
    let london = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(1, 30, 0, 0), hours(1))],
        0,
        0,
    );
    assert_eq!(
        span_at(&london, ts("2026-03-29T02:00:00Z")),
        LiveSpan {
            start: ts("2026-03-29T01:30:00Z"),
            end: ts("2026-03-29T02:30:00Z")
        }
    );
    assert_eq!(
        london.expectation_at(ts("2026-03-29T01:00:00Z")).until(),
        Some(ts("2026-03-29T01:30:00Z"))
    );
    // New York, 2026-03-08: 02:00 EST jumps to 03:00 EDT. 02:30 for two hours starts at 03:30
    // EDT and ends at its local end, 04:30 EDT: one real hour.
    let new_york = spec(
        "America/New_York",
        vec![weekly(&[Weekday::Sunday], time(2, 30, 0, 0), hours(2))],
        0,
        0,
    );
    assert_eq!(
        span_at(&new_york, ts("2026-03-08T08:00:00Z")),
        LiveSpan {
            start: ts("2026-03-08T07:30:00Z"),
            end: ts("2026-03-08T08:30:00Z")
        }
    );
    // A week later the same window is two hours again, on EDT.
    assert_eq!(
        span_at(&new_york, ts("2026-03-15T07:00:00Z")),
        LiveSpan {
            start: ts("2026-03-15T06:30:00Z"),
            end: ts("2026-03-15T08:30:00Z")
        }
    );
}

#[test]
fn a_start_inside_a_fall_back_overlap_takes_the_earlier_instant() {
    // London, 2026-10-25: 02:00 BST falls back to 01:00 GMT, so 01:30 happens twice. A window
    // from 01:30 for an hour starts at the first 01:30 (BST) and ends at 02:30 GMT, after both:
    // two real hours.
    let london = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(1, 30, 0, 0), hours(1))],
        0,
        0,
    );
    assert_eq!(
        span_at(&london, ts("2026-10-25T01:00:00Z")),
        LiveSpan {
            start: ts("2026-10-25T00:30:00Z"),
            end: ts("2026-10-25T02:30:00Z")
        }
    );
    // New York, 2026-11-01: 02:00 EDT falls back to 01:00 EST.
    let new_york = spec(
        "America/New_York",
        vec![weekly(&[Weekday::Sunday], time(1, 30, 0, 0), hours(1))],
        0,
        0,
    );
    assert_eq!(
        span_at(&new_york, ts("2026-11-01T06:00:00Z")),
        LiveSpan {
            start: ts("2026-11-01T05:30:00Z"),
            end: ts("2026-11-01T07:30:00Z")
        }
    );
}

#[test]
fn an_end_inside_a_fall_back_overlap_takes_the_later_instant() {
    // Ending at the second 01:30 keeps the stream expected live through both: a missed outage
    // is worse than a false page.
    let london = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(0, 30, 0, 0), hours(1))],
        0,
        0,
    );
    assert_eq!(
        span_at(&london, ts("2026-10-25T00:00:00Z")),
        LiveSpan {
            start: ts("2026-10-24T23:30:00Z"),
            end: ts("2026-10-25T01:30:00Z")
        }
    );
}

#[test]
fn a_window_over_a_clock_change_ends_at_its_local_end() {
    // From midnight for four hours of local time: three real hours in spring, five in autumn.
    let london = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(0, 0, 0, 0), hours(4))],
        0,
        0,
    );
    let spring = span_at(&london, ts("2026-03-29T01:00:00Z"));
    assert_eq!(
        spring,
        LiveSpan {
            start: ts("2026-03-29T00:00:00Z"),
            end: ts("2026-03-29T03:00:00Z")
        }
    );
    let autumn = span_at(&london, ts("2026-10-25T01:00:00Z"));
    assert_eq!(
        autumn,
        LiveSpan {
            start: ts("2026-10-24T23:00:00Z"),
            end: ts("2026-10-25T04:00:00Z")
        }
    );
    let new_york = spec(
        "America/New_York",
        vec![weekly(&[Weekday::Sunday], time(0, 0, 0, 0), hours(4))],
        0,
        0,
    );
    assert_eq!(
        span_at(&new_york, ts("2026-03-08T06:00:00Z")),
        LiveSpan {
            start: ts("2026-03-08T05:00:00Z"),
            end: ts("2026-03-08T08:00:00Z")
        }
    );
    assert_eq!(
        span_at(&new_york, ts("2026-11-01T06:00:00Z")),
        LiveSpan {
            start: ts("2026-11-01T04:00:00Z"),
            end: ts("2026-11-01T09:00:00Z")
        }
    );
}

#[test]
fn the_next_boundary_crosses_a_clock_change() {
    // Saturday evening before London springs forward: the Sunday 09:00 start is 08:00 UTC.
    let london = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(9, 0, 0, 0), hours(2))],
        60,
        0,
    );
    let off = london.expectation_at(ts("2026-03-28T20:00:00Z"));
    assert_eq!(off.next_boundary(), Some(ts("2026-03-29T08:00:00Z")));
    let start = london.expectation_at(ts("2026-03-29T08:00:00Z"));
    assert_eq!(start.next_boundary(), Some(ts("2026-03-29T08:01:00Z")));
    let judged = london.expectation_at(ts("2026-03-29T08:01:00Z"));
    assert_eq!(judged.next_boundary(), Some(ts("2026-03-29T10:00:00Z")));
    // And the Sunday before, on GMT, the same window is an hour later in UTC.
    let earlier = london.expectation_at(ts("2026-03-21T20:00:00Z"));
    assert_eq!(earlier.next_boundary(), Some(ts("2026-03-22T09:00:00Z")));
}

// --- the missed-start hold ---------------------------------------------------------------------

/// The channel's status at `at`, from changes in time order.
fn status_at(changes: &[(Timestamp, Status)], at: Timestamp) -> Status {
    changes
        .iter()
        .rev()
        .find(|(when, _)| *when <= at)
        .map_or(Status::Unknown, |(_, status)| *status)
}

/// "Stream down" (open after 10 s, resolve after 60 s) judged once a second from `from` to
/// `to`, the way the hook and the alerts loop between them see it: the channel's status read
/// through its schedule's expectation.
fn judge(
    spec: &ScheduleSpec,
    changes: &[(Timestamp, Status)],
    from: Timestamp,
    to: Timestamp,
) -> Vec<Transition> {
    let condition = Condition::Status(StatusCondition::down());
    let hold = Hold::from_seconds(10, 60).unwrap();
    let mut state = AlertState::new();
    let mut next = 0_u128;
    let mut mint = || {
        next += 1;
        IncidentId::from_uuid(Uuid::from_u128(next))
    };
    let mut out = Vec::new();
    let mut at = from;
    while at <= to {
        let truth = condition.judge(&ChannelFacts {
            status: status_at(changes, at),
        });
        let reading = spec.expectation_at(at).reading(truth);
        out.extend(state.read(at, reading, hold, &mut mint));
        at = at.checked_add(secs(1)).unwrap();
    }
    out
}

fn opened(at: &str) -> Transition {
    Transition::Opened {
        incident: IncidentId::from_uuid(Uuid::from_u128(1)),
        at: ts(at),
    }
}

#[test]
fn a_stream_that_misses_its_start_pages_once_the_start_grace_passes() {
    // A one-off show at 20:00 London time (19:00 UTC in May), a minute's grace. The stream has
    // been down since before it: 404 on its multivariant playlist.
    let show = Window::once(ts("2026-05-14T19:00:00Z"), ts("2026-05-14T21:00:00Z")).unwrap();
    let spec = spec("Europe/London", vec![show], 60, 0);
    let changes = [(ts("2026-05-14T18:00:00Z"), Status::Down)];
    let transitions = judge(
        &spec,
        &changes,
        ts("2026-05-14T18:30:00Z"),
        ts("2026-05-14T19:30:00Z"),
    );
    assert_eq!(
        transitions,
        [opened("2026-05-14T19:01:10Z")],
        "start + grace + open_after"
    );
}

#[test]
fn a_stream_that_starts_within_the_grace_never_pages() {
    let show = Window::once(ts("2026-05-14T19:00:00Z"), ts("2026-05-14T21:00:00Z")).unwrap();
    let spec = spec("Europe/London", vec![show], 60, 0);
    let changes = [
        (ts("2026-05-14T18:00:00Z"), Status::Down),
        (ts("2026-05-14T19:00:45Z"), Status::Up),
    ];
    assert_eq!(
        judge(
            &spec,
            &changes,
            ts("2026-05-14T18:30:00Z"),
            ts("2026-05-14T19:30:00Z")
        ),
        []
    );
}

#[test]
fn a_stream_that_goes_down_after_the_grace_pages_after_open_after() {
    let show = Window::once(ts("2026-05-14T19:00:00Z"), ts("2026-05-14T21:00:00Z")).unwrap();
    let spec = spec("Europe/London", vec![show], 60, 0);
    let changes = [
        (ts("2026-05-14T18:00:00Z"), Status::Up),
        (ts("2026-05-14T19:20:00Z"), Status::Down),
    ];
    assert_eq!(
        judge(
            &spec,
            &changes,
            ts("2026-05-14T18:30:00Z"),
            ts("2026-05-14T19:30:00Z")
        ),
        [opened("2026-05-14T19:20:10Z")]
    );
}

#[test]
fn a_stream_outside_its_window_never_pages() {
    // Down all afternoon, before the show and after it: nothing (exit check E3).
    let show = Window::once(ts("2026-05-14T19:00:00Z"), ts("2026-05-14T21:00:00Z")).unwrap();
    let spec = spec("Europe/London", vec![show], 60, 0);
    let changes = [
        (ts("2026-05-14T12:00:00Z"), Status::Down),
        (ts("2026-05-14T18:59:00Z"), Status::Up),
        (ts("2026-05-14T21:01:00Z"), Status::Down),
    ];
    assert_eq!(
        judge(
            &spec,
            &changes,
            ts("2026-05-14T12:00:00Z"),
            ts("2026-05-14T23:00:00Z")
        ),
        []
    );
}

#[test]
fn an_incident_open_at_the_end_of_its_window_resolves_as_the_schedule_ends() {
    // An ENDLIST or a stall just after the end is quiet, and an incident still open then
    // closes with schedule_ended rather than waiting for a recovery that will not come.
    let show = Window::once(ts("2026-05-14T19:00:00Z"), ts("2026-05-14T21:00:00Z")).unwrap();
    let spec = spec("Europe/London", vec![show], 60, 0);
    let changes = [
        (ts("2026-05-14T18:00:00Z"), Status::Up),
        (ts("2026-05-14T20:50:00Z"), Status::Down),
    ];
    let transitions = judge(
        &spec,
        &changes,
        ts("2026-05-14T18:30:00Z"),
        ts("2026-05-14T22:00:00Z"),
    );
    assert_eq!(
        transitions,
        [
            opened("2026-05-14T20:50:10Z"),
            Transition::Resolved {
                incident: IncidentId::from_uuid(Uuid::from_u128(1)),
                at: ts("2026-05-14T21:00:00Z"),
                resolution: Resolution::ScheduleEnded
            }
        ]
    );
}

// --- a window a spring-forward change shortens ------------------------------------------------

/// Sunday 00:00 in London for two hours, an hour's start grace and half an hour's end grace:
/// valid on paper (two hours against an hour and a half), but on 2026-03-29 the clocks skip
/// from 01:00 to 02:00, so the window lasts one real hour, no longer than both graces.
fn short_sunday() -> ScheduleSpec {
    spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(0, 0, 0, 0), hours(2))],
        3600,
        1800,
    )
}

#[test]
fn a_window_a_spring_forward_change_shortens_is_still_judged() {
    // The occurrence lasts half its local duration, so each grace is halved: judged from
    // 00:30 to 00:45 UTC instead of never.
    let london = short_sunday();
    assert_eq!(
        span_at(&london, ts("2026-03-29T00:30:00Z")),
        LiveSpan {
            start: ts("2026-03-29T00:00:00Z"),
            end: ts("2026-03-29T01:00:00Z")
        }
    );
    let start = london.expectation_at(ts("2026-03-29T00:00:00Z"));
    assert!(!start.judged());
    assert_eq!(start.next_boundary(), Some(ts("2026-03-29T00:30:00Z")));
    let judged = london.expectation_at(ts("2026-03-29T00:40:00Z"));
    assert!(judged.judged(), "a stream that dies at 00:40 must page");
    assert_eq!(judged.next_boundary(), Some(ts("2026-03-29T00:45:00Z")));
    assert!(!london.expectation_at(ts("2026-03-29T00:45:00Z")).judged());
    // A week earlier, on GMT, the window keeps its two hours and its whole graces.
    assert!(!london.expectation_at(ts("2026-03-22T00:59:59Z")).judged());
    assert!(london.expectation_at(ts("2026-03-22T01:00:00Z")).judged());
    assert!(!london.expectation_at(ts("2026-03-22T01:30:00Z")).judged());
    // And in autumn the window lasts three real hours with its graces whole.
    assert!(!london.expectation_at(ts("2026-10-24T23:59:59Z")).judged());
    assert!(london.expectation_at(ts("2026-10-25T00:00:00Z")).judged());
    assert!(!london.expectation_at(ts("2026-10-25T01:30:00Z")).judged());
    // Graces exactly as long as the occurrence would leave none of it judged: they shrink too.
    let exact = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Sunday], time(0, 0, 0, 0), hours(2))],
        1800,
        1800,
    );
    assert!(!exact.expectation_at(ts("2026-03-29T00:14:59Z")).judged());
    assert!(exact.expectation_at(ts("2026-03-29T00:15:00Z")).judged());
    assert!(!exact.expectation_at(ts("2026-03-29T00:45:00Z")).judged());
}

#[test]
fn an_overnight_window_the_change_shortens_keeps_graces_that_still_fit() {
    // Saturday 22:00 to Sunday 06:00 in London with ten minutes of grace at each end lasts
    // seven real hours on the spring-forward night, far longer than both graces. The change at
    // 01:00 has nothing to do with how late the stream starts, so a stream up nine minutes
    // late is inside the grace the operator chose, as on any other night.
    let overnight = spec(
        "Europe/London",
        vec![weekly(&[Weekday::Saturday], time(22, 0, 0, 0), hours(8))],
        600,
        600,
    );
    assert_eq!(
        span_at(&overnight, ts("2026-03-29T01:00:00Z")),
        LiveSpan {
            start: ts("2026-03-28T22:00:00Z"),
            end: ts("2026-03-29T05:00:00Z")
        }
    );
    assert!(
        !overnight
            .expectation_at(ts("2026-03-28T22:09:59Z"))
            .judged()
    );
    assert!(
        overnight
            .expectation_at(ts("2026-03-28T22:10:00Z"))
            .judged()
    );
    assert!(
        overnight
            .expectation_at(ts("2026-03-29T04:49:59Z"))
            .judged()
    );
    assert!(
        !overnight
            .expectation_at(ts("2026-03-29T04:50:00Z"))
            .judged()
    );
    let nine_minutes_late = [
        (ts("2026-03-28T21:00:00Z"), Status::Down),
        (ts("2026-03-28T22:09:00Z"), Status::Up),
    ];
    assert_eq!(
        judge(
            &overnight,
            &nine_minutes_late,
            ts("2026-03-28T21:30:00Z"),
            ts("2026-03-28T23:00:00Z")
        ),
        []
    );
}

#[test]
fn a_stream_that_never_starts_on_the_spring_forward_day_pages() {
    let changes = [(ts("2026-03-28T23:00:00Z"), Status::Down)];
    assert_eq!(
        judge(
            &short_sunday(),
            &changes,
            ts("2026-03-28T23:30:00Z"),
            ts("2026-03-29T01:30:00Z")
        ),
        [
            opened("2026-03-29T00:30:10Z"),
            Transition::Resolved {
                incident: IncidentId::from_uuid(Uuid::from_u128(1)),
                at: ts("2026-03-29T00:45:00Z"),
                resolution: Resolution::ScheduleEnded
            }
        ]
    );
}

#[test]
fn a_shortened_occurrence_merged_with_another_window_keeps_the_graces_at_its_edges() {
    // The short Sunday lasts one real hour on 2026-03-29, less than its hour and a half of
    // graces, so they shrink to 30 and 15 minutes. A one-off window from the same start, ended
    // later, merges into it: the smaller start grace of the two applies, and the end grace is
    // the one of the occurrence that ends the span, the one-off's whole 30 minutes.
    let overrun = Window::once(ts("2026-03-29T00:00:00Z"), ts("2026-03-29T01:40:00Z")).unwrap();
    let mut windows = short_sunday().windows().to_vec();
    windows.push(overrun);
    let london = spec("Europe/London", windows, 3600, 1800);
    assert_eq!(
        span_at(&london, ts("2026-03-29T00:30:00Z")),
        LiveSpan {
            start: ts("2026-03-29T00:00:00Z"),
            end: ts("2026-03-29T01:40:00Z")
        }
    );
    assert!(!london.expectation_at(ts("2026-03-29T00:29:59Z")).judged());
    assert!(london.expectation_at(ts("2026-03-29T00:30:00Z")).judged());
    assert!(london.expectation_at(ts("2026-03-29T01:09:59Z")).judged());
    assert!(!london.expectation_at(ts("2026-03-29T01:10:00Z")).judged());
}
