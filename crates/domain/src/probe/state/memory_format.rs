//! The stored form of [`EndpointState`] belongs to [`EndpointState::MEMORY_FORMAT`], and this
//! test holds the two together (ADR 0015; CONTRIBUTING, "Stored probe state").
//!
//! Ingestion reads a stored state back only when the row's format is this build's. A change to
//! the stored form that keeps the number would therefore be decoded blindly by the next build:
//! a renamed field reads back as missing, a reinterpreted one is misjudged, a new one fails to
//! decode and the row is set aside as damaged. Hence the rule: any change to the stored form
//! raises the number in the same change. This test enforces it three ways:
//!
//! - the representative state is built with struct literals (`history/representative.rs`), so
//!   adding, removing or renaming a field of a stored type stops it compiling;
//! - [`stored_enum_variants`] matches every stored enum without a wildcard, so a new variant
//!   stops it compiling until it is listed;
//! - the snapshot `memory_format_v{N}` pins the stored JSON, and [`FORMATS`] pins a digest of
//!   it per format. Re-recording the snapshot alone cannot make a changed form pass: the
//!   digest of the current format must match too, and a line of [`FORMATS`] is never edited.
//!   Raising the number names a new snapshot and appends a line.

use std::collections::BTreeMap;

use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::EndpointState;
use crate::probe::history::representative::{at, history, key};
use crate::probe::{
    CheckKind, CheckResult, FailureKind, LagReading, Level, Progress, Severity, Status,
    TimelineReset, TimelineStep, UnseenSegments, Verdict,
};

/// Every memory format this repository has written, with the FNV-1a digest of its pinned form
/// (the compact JSON of [`pinned`]). Append a line when raising `MEMORY_FORMAT`; never edit
/// one, because rows of that format may exist.
const FORMATS: [(u32, u64); 5] = [
    (1, 0x85cd_9896_7340_ca12),
    (2, 0x52b9_59d6_24f6_a794),
    (3, 0xd8d5_d161_7f18_1610),
    (4, 0xcfdc_065a_045a_8bd3),
    (5, 0xb7fd_765a_59fd_a773),
];

fn representative() -> EndpointState {
    // One result of each severity, the advisory and the degraded one warning.
    let results = [
        (
            CheckKind::PlaylistStalled,
            Verdict::fail("no new segment for 26.0 s (4.3 target durations)")
                .on(&key("video/720p.m3u8")),
            at(56),
            Severity::Down,
        ),
        (
            CheckKind::SegmentSlow,
            Verdict::warn("a segment took 0.9 of its duration to download"),
            at(57),
            Severity::Down,
        ),
        (
            CheckKind::LiveEdge,
            Verdict::unknown("measuring: the agent's clock is not trusted"),
            at(59),
            Severity::Down,
        ),
        (
            CheckKind::ManifestUnreachable,
            Verdict::ok("reachable"),
            at(0),
            Severity::Down,
        ),
        (
            CheckKind::ProductionRate,
            Verdict::warn("1 new segment in 18 s, slower than real time"),
            at(58),
            Severity::Degraded,
        ),
        (
            CheckKind::CadenceIrregular,
            Verdict::warn("segment durations vary by 2.17 s across the playlist")
                .on(&key("video/360p.m3u8")),
            at(41),
            Severity::Advisory,
        ),
    ];
    EndpointState {
        history: history(),
        results: results
            .into_iter()
            .map(|(kind, verdict, since, severity)| {
                (
                    kind,
                    CheckResult {
                        kind,
                        verdict,
                        since,
                        severity,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>(),
        status: Status::Down,
        status_since: Some(at(56)),
        last_observation_at: Some(at(60)),
    }
}

/// Every variant of each stored enum, as it is stored. The matches name every variant without
/// a wildcard, so a new variant stops this compiling until it is listed here too, and its form
/// is pinned with the rest.
fn stored_enum_variants() -> Value {
    let failure_kinds = [
        FailureKind::HttpStatus(404),
        FailureKind::Timeout,
        FailureKind::Network,
        FailureKind::Blocked,
        FailureKind::TooLarge,
        FailureKind::Invalid,
    ];
    for kind in failure_kinds {
        match kind {
            FailureKind::HttpStatus(_)
            | FailureKind::Timeout
            | FailureKind::Network
            | FailureKind::Blocked
            | FailureKind::TooLarge
            | FailureKind::Invalid => {}
        }
    }
    let lag_readings = [
        LagReading::Measured {
            at: at(1),
            lag: SignedDuration::from_millis(12_250),
        },
        LagReading::NoTimestamps,
        LagReading::ClockUntrusted { offset: None },
    ];
    for reading in lag_readings {
        match reading {
            LagReading::Measured { .. }
            | LagReading::NoTimestamps
            | LagReading::ClockUntrusted { .. } => {}
        }
    }
    let timeline_resets = [
        TimelineReset::Step(TimelineStep {
            at: at(2),
            sequence: 40,
            jump: SignedDuration::from_secs(3_600),
        }),
        TimelineReset::Unseen(UnseenSegments {
            at: at(3),
            first: 41,
            last: 41,
        }),
    ];
    for reset in timeline_resets {
        match reset {
            TimelineReset::Step(_) | TimelineReset::Unseen(_) => {}
        }
    }
    let levels = [Level::Ok, Level::Unknown, Level::Warn, Level::Fail];
    for level in levels {
        match level {
            Level::Ok | Level::Unknown | Level::Warn | Level::Fail => {}
        }
    }
    for status in Status::ALL {
        match status {
            Status::Up | Status::Degraded | Status::Down | Status::Unknown => {}
        }
    }
    for severity in Severity::ALL {
        match severity {
            Severity::Down | Severity::Degraded | Severity::Advisory => {}
        }
    }
    for kind in CheckKind::ALL {
        match kind {
            CheckKind::ManifestUnreachable
            | CheckKind::ManifestInvalid
            | CheckKind::StreamEnded
            | CheckKind::PlaylistStalled
            | CheckKind::ProductionRate
            | CheckKind::LiveEdge
            | CheckKind::SegmentMissing
            | CheckKind::SegmentSlow
            | CheckKind::RenditionMissing
            | CheckKind::CadenceIrregular
            | CheckKind::TimestampsAhead
            | CheckKind::LatencyHigh
            | CheckKind::WindowShort
            | CheckKind::TargetDurationInflated
            | CheckKind::SegmentExceedsTarget
            | CheckKind::SpecBreach => {}
        }
    }
    json!({
        "failure_kind": failure_kinds,
        "lag_reading": lag_readings,
        "timeline_reset": timeline_resets,
        "level": levels,
        "status": Status::ALL,
        "severity": Severity::ALL,
        "check_kind": CheckKind::ALL,
    })
}

/// What the snapshot and the digest pin: the format number, the representative state as
/// stored, and every enum variant as stored.
fn pinned() -> Value {
    sorted(json!({
        "memory_format": EndpointState::MEMORY_FORMAT,
        "state": serde_json::to_value(representative()).expect("serialises"),
        "variants": stored_enum_variants(),
    }))
}

/// The same value with every object's keys in sorted order, whichever map serde_json keeps,
/// so the digest does not change if some crate turns on its `preserve_order` feature.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(name, inner)| (name, sorted(inner)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        scalar @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => scalar,
    }
}

/// FNV-1a, 64 bits: small, stable across Rust releases (unlike the standard library's
/// hasher), and enough to tell two forms apart.
fn digest(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[test]
fn the_stored_form_is_pinned_to_its_memory_format() {
    let pinned = pinned();
    insta::with_settings!({
        description => "The stored form of EndpointState for one MEMORY_FORMAT. If this changed, \
                        raise EndpointState::MEMORY_FORMAT and append to FORMATS instead of \
                        re-recording (CONTRIBUTING, \"Stored probe state\")."
    }, {
        insta::assert_snapshot!(
            format!("memory_format_v{}", EndpointState::MEMORY_FORMAT),
            serde_json::to_string_pretty(&pinned).expect("serialises")
        );
    });

    let compact = serde_json::to_string(&pinned).expect("serialises");
    let digest = digest(&compact);
    let numbers: Vec<u32> = FORMATS.iter().map(|(format, _)| *format).collect();
    let expected: Vec<u32> = (1..=EndpointState::MEMORY_FORMAT).collect();
    assert_eq!(
        numbers,
        expected,
        "FORMATS has one line per format from 1 to MEMORY_FORMAT, in order: append \
         ({}, {digest:#018x})",
        EndpointState::MEMORY_FORMAT,
    );
    assert_eq!(
        FORMATS.last().map(|(_, hash)| *hash),
        Some(digest),
        "the stored form of format {} changed: raise MEMORY_FORMAT instead of editing its \
         line, record the new snapshot, and append the line this test then asks for",
        EndpointState::MEMORY_FORMAT,
    );
}

#[test]
fn the_representative_state_reads_back_whole() {
    let state = representative();
    let stored = serde_json::to_string(&state).expect("serialises");
    let back: EndpointState = serde_json::from_str(&stored).expect("decodes");
    assert_eq!(back, state);
}

/// A progress point keeps its arrival bounds as distances from the read's start, so they must
/// read back to the nanosecond wherever in jiff's range the three times fall, and a distance
/// that lands outside the range is refused rather than clamped or wrapped.
#[test]
fn a_progress_point_reads_back_exactly_anywhere_in_time() {
    let points = [
        (Timestamp::MIN, Some(Timestamp::MAX), Timestamp::MAX),
        (Timestamp::MAX, Some(Timestamp::MIN), Timestamp::MIN),
        (at(54), Some(at(39)), at(54)),
        (at(59), None, at(60)),
    ];
    for (start, arrived_after, arrived_by) in points {
        let point = Progress {
            at: start,
            sequence: u64::MAX,
            arrived_after,
            arrived_by,
        };
        let stored = serde_json::to_string(&point).expect("serialises");
        let back: Progress = serde_json::from_str(&stored).expect("decodes");
        assert_eq!(back, point, "{stored}");
    }

    let latest = Timestamp::MAX.as_nanosecond();
    for outside in [format!("[{latest},1,-1,0]"), format!("[{latest},1,null,1]")] {
        let refused = serde_json::from_str::<Progress>(&outside).expect_err(&outside);
        assert!(
            refused.to_string().contains("out of range"),
            "{outside}: {refused}"
        );
    }
}

#[test]
fn the_digest_is_fnv_1a() {
    // The published FNV-1a 64 test vectors.
    assert_eq!(digest(""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(digest("a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(digest("foobar"), 0x8594_4171_f739_67e8);
}
