#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
//! Properties of the fake origin over random stream shapes, clocks and fault sequences:
//!
//! - every playlist it serves parses with zero diagnostics;
//! - every segment a served media playlist lists can be fetched (unless a segment status
//!   fault is in force), stale copies included;
//! - with no fault in force, a media playlist is the wall-clock window.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use serde_json::{Value, json};
use stonefly_application::ports::Clock;
use stonefly_infra_media::hls::{self, Playlist};
use stonefly_testkit::FixedClock;
use stonefly_testkit::origin::{
    Fault, Origin, OriginConfig, SegmentError, SegmentRequest, SegmentSource, SyntheticSegments,
};
use tower::ServiceExt;

#[derive(Debug)]
struct Looping(u64);

impl SegmentSource for Looping {
    fn kind(&self) -> &'static str {
        "looping-test"
    }

    fn loop_length(&self) -> Option<u64> {
        Some(self.0)
    }

    fn check(&self, _config: &OriginConfig) -> Result<(), SegmentError> {
        Ok(())
    }

    fn segment(&self, _request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError> {
        Ok(Bytes::from_static(b"looping"))
    }
}

#[derive(Debug, Clone)]
enum Step {
    Advance(i64),
    Apply(Value),
    Clear,
}

fn fault() -> impl Strategy<Value = Value> {
    let rendition = prop_oneof![Just("a"), Just("b"), Just("c")];
    prop_oneof![
        Just(json!({"kind": "stall"})),
        Just(json!({"kind": "end_list"})),
        (prop_oneof![Just("master"), Just("media"), Just("segment")], 400u16..600)
            .prop_map(|(target, status)| json!({"kind": "http_status", "target": target, "status": status})),
        (rendition.clone(), 400u16..600).prop_map(|(rendition, status)| {
            json!({"kind": "http_status", "target": "media", "status": status, "rendition": rendition})
        }),
        rendition.prop_map(|rendition| json!({"kind": "drop_rendition", "rendition": rendition})),
        (-5_000i64..5_000)
            .prop_filter("non-zero", |by| *by != 0)
            .prop_map(|by| json!({"kind": "sequence_jump", "by": by})),
        (-86_400i64..86_400)
            .prop_filter("non-zero", |by| *by != 0)
            .prop_map(|by| json!({"kind": "pdt_skew", "by": format!("{by}s")})),
        Just(json!({"kind": "require_token", "token": "tok"})),
        (1u32..4, 1u32..4)
            .prop_map(|(every, behind)| json!({"kind": "stale_cache", "every": every, "behind": behind})),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0i64..20_000).prop_map(Step::Advance),
        3 => fault().prop_map(Step::Apply),
        1 => Just(Step::Clear),
    ]
}

/// Segment durations in milliseconds with a window that keeps three target durations.
fn shape() -> impl Strategy<Value = (i64, u32)> {
    prop_oneof![
        Just(1_000i64),
        Just(1_500),
        Just(2_000),
        Just(4_000),
        Just(6_006)
    ]
    .prop_flat_map(|millis| {
        let target = (millis + 999) / 1_000;
        let minimum = u32::try_from((target * 3_000 + millis - 1) / millis)
            .unwrap()
            .max(4);
        (Just(millis), minimum..minimum + 8)
    })
}

struct Reply {
    status: StatusCode,
    body: Bytes,
}

async fn get(origin: &Origin, path: &str) -> Reply {
    let response = origin
        .router()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply { status, body }
}

fn parse_clean(body: &[u8]) -> Playlist {
    let text = String::from_utf8_lossy(body);
    let parsed = hls::parse(body).unwrap_or_else(|invalid| panic!("{invalid}\n{text}"));
    assert!(
        parsed.diagnostics.is_empty(),
        "{:?}\n{text}",
        parsed.diagnostics
    );
    parsed.playlist
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn every_playlist_served_is_clean_and_every_listed_segment_is_served(
        (millis, window) in shape(),
        loop_length in prop_oneof![Just(None), (1u64..20).prop_map(Some)],
        start in 0i64..100_000,
        steps in proptest::collection::vec(step(), 1..25),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let config = OriginConfig::from_json(&json!({"streams": [{
                "name": "demo",
                "segment_duration": format!("{millis}ms"),
                "window": window,
                "epoch": "2026-01-01T00:00:00Z",
                "renditions": [
                    {"name": "a", "bandwidth": 3000, "codecs": "avc1.64001f"},
                    {"name": "b", "bandwidth": 2000, "codecs": "avc1.64001f"},
                    {"name": "c", "bandwidth": 1000, "codecs": "avc1.64001f"}
                ]
            }]}).to_string()).unwrap();
            let epoch: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
            let clock = Arc::new(FixedClock::at(epoch.checked_add(SignedDuration::from_millis(start)).unwrap()));
            let source: Arc<dyn SegmentSource> = match loop_length {
                Some(length) => Arc::new(Looping(length)),
                None => Arc::new(SyntheticSegments),
            };
            let origin = Origin::new(config, clock.clone(), source).unwrap();
            let mut segment_statuses: Vec<StatusCode> = Vec::new();
            let mut faults_in_force = 0usize;

            for step in steps {
                match step {
                    Step::Advance(by) => clock.advance(SignedDuration::from_millis(by)),
                    Step::Apply(fault) => {
                        let parsed: Fault = serde_json::from_value(fault.clone()).unwrap();
                        // Some faults are refused in some states (the last rendition, a jump
                        // below zero); a refusal must leave the stream as it was.
                        let before = origin.status("demo").unwrap().faults;
                        match origin.apply_fault("demo", parsed) {
                            Ok(_) => {
                                faults_in_force += 1;
                                if fault["kind"] == "http_status" && fault["target"] == "segment" {
                                    let status = u16::try_from(fault["status"].as_u64().unwrap()).unwrap();
                                    segment_statuses.push(StatusCode::from_u16(status).unwrap());
                                }
                            }
                            Err(_) => prop_assert_eq!(origin.status("demo").unwrap().faults, before),
                        }
                    }
                    Step::Clear => {
                        origin.clear_faults("demo").unwrap();
                        segment_statuses.clear();
                        faults_in_force = 0;
                    }
                }

                let master = get(&origin, "/live/demo/master.m3u8?token=tok").await;
                if master.status == StatusCode::OK {
                    parse_clean(&master.body);
                }
                for rendition in ["a", "b", "c"] {
                    let reply = get(&origin, &format!("/live/demo/{rendition}/index.m3u8?token=tok")).await;
                    if reply.status != StatusCode::OK {
                        // Only an injected status or a stream that has not started yet.
                        prop_assert!(
                            reply.status.as_u16() >= 400 && (faults_in_force > 0 || reply.status == StatusCode::NOT_FOUND),
                            "{} for {rendition}", reply.status
                        );
                        continue;
                    }
                    let Playlist::Media(media) = parse_clean(&reply.body) else {
                        panic!("not a media playlist");
                    };
                    for uri in [&media.segments[0].uri, &media.segments[media.segments.len() - 1].uri] {
                        let segment = get(&origin, &format!("/live/demo/{rendition}/{uri}")).await;
                        prop_assert!(
                            segment.status == StatusCode::OK || segment_statuses.contains(&segment.status),
                            "{uri} answered {}", segment.status
                        );
                    }
                    if faults_in_force == 0 {
                        let elapsed = elapsed_millis(&clock, epoch);
                        let completed = u64::try_from(elapsed / millis).unwrap();
                        let first = completed - 1 - u64::from(window - 1).min(completed - 1);
                        prop_assert_eq!(media.media_sequence, first);
                        prop_assert_eq!(media.newest_sequence(), Some(completed - 1));
                    }
                }
            }
            Ok(())
        })?;
    }
}

fn elapsed_millis(clock: &FixedClock, epoch: Timestamp) -> i64 {
    (clock.now().as_millisecond() - epoch.as_millisecond()).max(0)
}
