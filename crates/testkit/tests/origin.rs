#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
//! The fake origin through its HTTP routes: the timeline, the window, each fault, and the
//! control API. Every playlist these tests read is parsed by the probe's own parser and must
//! come back with zero diagnostics.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use stonefly_infra_media::hls::{self, MediaPlaylist, MultivariantPlaylist, Playlist};
use stonefly_testkit::FixedClock;
use stonefly_testkit::origin::{
    Origin, OriginConfig, RunningOrigin, SegmentError, SegmentRequest, SegmentSource,
    SyntheticSegments,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const SEGMENT: SignedDuration = SignedDuration::from_secs(4);
const MEDIA: &str = "/live/demo/720p/index.m3u8";

fn epoch() -> Timestamp {
    "2026-01-01T00:00:00Z".parse().unwrap()
}

fn seconds(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

/// Segment `n` of the built-in stream starts here.
fn start_of(n: i64) -> Timestamp {
    epoch()
        .checked_add(SEGMENT * i32::try_from(n).unwrap())
        .unwrap()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn header(&self, name: header::HeaderName) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| panic!("{err}: {}", self.text()))
    }
}

/// Parses a playlist with the probe's parser and insists on zero diagnostics.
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

fn as_media(playlist: Playlist) -> MediaPlaylist {
    match playlist {
        Playlist::Media(media) => media,
        Playlist::Multivariant(other) => panic!("expected a media playlist, got {other:?}"),
    }
}

fn as_multivariant(playlist: Playlist) -> MultivariantPlaylist {
    match playlist {
        Playlist::Multivariant(multivariant) => multivariant,
        Playlist::Media(other) => panic!("expected a multivariant playlist, got {other:?}"),
    }
}

struct Harness {
    clock: Arc<FixedClock>,
    origin: Origin,
}

impl Harness {
    fn new() -> Self {
        Self::with_source(Arc::new(SyntheticSegments))
    }

    /// The built-in configuration at 1,000 segments and one second past its epoch: segment 999
    /// is the newest complete one, and the window lists 994 to 999.
    fn with_source(source: Arc<dyn SegmentSource>) -> Self {
        let clock = Arc::new(FixedClock::at(
            start_of(1_000).checked_add(seconds(1)).unwrap(),
        ));
        let origin = Origin::new(OriginConfig::builtin().unwrap(), clock.clone(), source).unwrap();
        Self { clock, origin }
    }

    fn advance(&self, by: SignedDuration) {
        self.clock.advance(by);
    }

    async fn get(&self, path: &str) -> Reply {
        self.get_with(path, &[]).await
    }

    async fn get_with(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let mut request = Request::get(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        send(self.origin.router(), request.body(Body::empty()).unwrap()).await
    }

    async fn control(&self, method: Method, path: &str, body: Option<&str>) -> Reply {
        let mut request = Request::builder().method(method).uri(path);
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_owned())
            }
            None => Body::empty(),
        };
        send(self.origin.control_router(), request.body(body).unwrap()).await
    }

    async fn fault(&self, fault: Value) -> Value {
        let reply = self
            .control(
                Method::POST,
                "/control/streams/demo/faults",
                Some(&fault.to_string()),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{fault}: {}", reply.text());
        reply.json()
    }

    async fn refused(&self, fault: Value) -> Reply {
        let reply = self
            .control(
                Method::POST,
                "/control/streams/demo/faults",
                Some(&fault.to_string()),
            )
            .await;
        assert_ne!(reply.status, StatusCode::OK, "{fault} was accepted");
        reply
    }

    async fn clear(&self) -> Value {
        let reply = self
            .control(Method::DELETE, "/control/streams/demo/faults", None)
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        reply.json()
    }

    async fn status(&self) -> Value {
        let reply = self
            .control(Method::GET, "/control/streams/demo/faults", None)
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        reply.json()
    }

    async fn media(&self, rendition: &str) -> MediaPlaylist {
        let reply = self
            .get(&format!("/live/demo/{rendition}/index.m3u8"))
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        as_media(parse_clean(&reply.body))
    }

    async fn master(&self) -> MultivariantPlaylist {
        let reply = self.get("/live/demo/master.m3u8").await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        as_multivariant(parse_clean(&reply.body))
    }
}

async fn send(router: axum::Router, request: Request<Body>) -> Reply {
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body,
    }
}

fn uris(media: &MediaPlaylist) -> Vec<&str> {
    media
        .segments
        .iter()
        .map(|segment| segment.uri.as_str())
        .collect()
}

fn discontinuities(media: &MediaPlaylist) -> Vec<u64> {
    (0..media.segments.len())
        .filter(|index| media.segments[*index].discontinuity)
        .map(|index| media.sequence_of(index))
        .collect()
}

/// A segment source whose content repeats every `0` segments, like rendered media.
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

    fn segment(&self, request: &SegmentRequest<'_>) -> Result<Bytes, SegmentError> {
        Ok(Bytes::from(format!("loop file {}", request.index % self.0)))
    }
}

// --- routes and the timeline ---------------------------------------------------------------

#[tokio::test]
async fn the_multivariant_playlist_lists_the_ladder() {
    let harness = Harness::new();
    let reply = harness.get("/live/demo/master.m3u8").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header(header::CONTENT_TYPE),
        Some("application/vnd.apple.mpegurl")
    );
    assert_eq!(reply.header(header::CACHE_CONTROL), Some("no-cache"));

    let master = as_multivariant(parse_clean(&reply.body));
    let ladder: Vec<(&str, Option<u64>, Option<&str>)> = master
        .variants
        .iter()
        .map(|variant| {
            (
                variant.uri.as_str(),
                variant.bandwidth,
                variant.codecs.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        ladder,
        [
            (
                "720p/index.m3u8",
                Some(2_800_000),
                Some("avc1.64001f,mp4a.40.2")
            ),
            (
                "540p/index.m3u8",
                Some(1_500_000),
                Some("avc1.64001f,mp4a.40.2")
            ),
            (
                "360p/index.m3u8",
                Some(800_000),
                Some("avc1.4d401e,mp4a.40.2")
            ),
        ]
    );
    let resolution = master.variants[0].resolution.unwrap();
    assert_eq!((resolution.width, resolution.height), (1280, 720));
    assert!(master.independent_segments);
}

#[tokio::test]
async fn media_playlists_follow_the_wall_clock() {
    let harness = Harness::new();
    let reply = harness.get(MEDIA).await;
    assert_eq!(
        reply.header(header::CONTENT_TYPE),
        Some("application/vnd.apple.mpegurl")
    );
    let media = as_media(parse_clean(&reply.body));
    assert_eq!(media.target_duration, 4);
    assert_eq!(media.media_sequence, 994);
    assert_eq!(media.discontinuity_sequence, 0);
    assert!(!media.end_list);
    assert!(media.independent_segments);
    assert_eq!(
        uris(&media),
        ["994.ts", "995.ts", "996.ts", "997.ts", "998.ts", "999.ts"]
    );
    for (index, segment) in media.segments.iter().enumerate() {
        assert_eq!(segment.duration, 4.0);
        assert!(!segment.discontinuity);
        let sequence = i64::try_from(media.sequence_of(index)).unwrap();
        assert_eq!(segment.program_date_time, Some(start_of(sequence)));
    }

    // The newest segment ended at most one segment duration ago: listed once complete.
    let newest_end = start_of(999).checked_add(SEGMENT).unwrap();
    assert!(newest_end <= start_of(1_000).checked_add(seconds(1)).unwrap());

    harness.advance(SignedDuration::from_millis(2_999));
    assert_eq!(harness.media("720p").await.media_sequence, 994);
    harness.advance(SignedDuration::from_millis(1));
    assert_eq!(harness.media("720p").await.media_sequence, 995);
    harness.advance(seconds(40));
    assert_eq!(harness.media("360p").await.media_sequence, 1_005);
}

#[tokio::test]
async fn segments_answer_inside_the_window_and_404_outside_it() {
    let harness = Harness::new();
    let newest = harness.get("/live/demo/720p/999.ts").await;
    assert_eq!(newest.status, StatusCode::OK);
    assert_eq!(newest.header(header::CONTENT_TYPE), Some("video/mp2t"));
    // 2.8 Mbit/s for 4 s, in whole 188-byte packets.
    assert_eq!(newest.body.len(), 1_400_000 / 188 * 188);
    assert!(newest.body[4..].starts_with(b"stonefly-testorigin demo/720p/999"));

    // Not published yet.
    assert_eq!(
        harness.get("/live/demo/720p/1000.ts").await.status,
        StatusCode::NOT_FOUND
    );
    // Out of the playlist, but RFC 8216 6.2.2 keeps a removed segment available for its own
    // duration plus the playlist's: 994 - (6 + 1) = 987 is the oldest still served.
    for sequence in [993, 987] {
        let reply = harness.get(&format!("/live/demo/720p/{sequence}.ts")).await;
        assert_eq!(reply.status, StatusCode::OK, "{sequence}");
    }
    assert_eq!(
        harness.get("/live/demo/720p/986.ts").await.status,
        StatusCode::NOT_FOUND
    );
    for name in ["abc.ts", "+999.ts", "999.mp4", "999", "-1.ts"] {
        let reply = harness.get(&format!("/live/demo/720p/{name}")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{name}");
    }
}

#[tokio::test]
async fn unknown_streams_and_renditions_answer_404_and_healthz_answers_ok() {
    let harness = Harness::new();
    for path in [
        "/live/nope/master.m3u8",
        "/live/nope/720p/index.m3u8",
        "/live/demo/4k/index.m3u8",
        "/live/demo/4k/999.ts",
        "/elsewhere",
    ] {
        assert_eq!(
            harness.get(path).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let health = harness.get("/healthz").await;
    assert_eq!(health.status, StatusCode::OK);
}

#[tokio::test]
async fn before_its_first_segment_completes_a_stream_has_no_media_playlist() {
    let clock = Arc::new(FixedClock::at(epoch().checked_add(seconds(3)).unwrap()));
    let origin = Origin::new(
        OriginConfig::builtin().unwrap(),
        clock.clone(),
        Arc::new(SyntheticSegments),
    )
    .unwrap();
    let request = || Request::get(MEDIA).body(Body::empty()).unwrap();
    assert_eq!(
        send(origin.router(), request()).await.status,
        StatusCode::NOT_FOUND
    );
    clock.advance(seconds(1));
    let reply = send(origin.router(), request()).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(uris(&as_media(parse_clean(&reply.body))), ["0.ts"]);
}

#[tokio::test]
async fn two_origins_agree_at_the_same_instant() {
    // What restarts and replicas rely on: the playlists are a function of the clock alone.
    let first = Harness::new();
    let second = Harness::new();
    first.advance(seconds(1_234));
    second.advance(seconds(1_234));
    for path in [
        "/live/demo/master.m3u8",
        "/live/demo/720p/index.m3u8",
        "/live/demo/540p/index.m3u8",
        "/live/demo/360p/index.m3u8",
    ] {
        assert_eq!(
            first.get(path).await.body,
            second.get(path).await.body,
            "{path}"
        );
    }
}

#[tokio::test]
async fn looping_media_marks_a_discontinuity_at_every_wrap() {
    let harness = Harness::with_source(Arc::new(Looping(4)));
    let media = harness.media("720p").await;
    // Window 994 to 999; the loop restarts at multiples of 4, so at 996.
    assert_eq!(discontinuities(&media), [996]);
    // Wraps before 994: 4, 8, ..., 992, which is 248 of them.
    assert_eq!(media.discontinuity_sequence, 248);
    let file = harness.get("/live/demo/720p/997.ts").await;
    assert_eq!(file.text(), "loop file 1");
}

// --- faults --------------------------------------------------------------------------------

#[tokio::test]
async fn a_stall_freezes_the_playlists_and_resumes_on_the_wall_clock() {
    let harness = Harness::new();
    let before = harness.get(MEDIA).await.body;
    let status = harness.fault(json!({"kind": "stall"})).await;
    assert_eq!(status["frozen_since"], json!("2026-01-01T01:06:41Z"));
    assert_eq!(status["faults"][0]["kind"], "stall");

    harness.advance(seconds(20));
    assert_eq!(
        harness.get(MEDIA).await.body,
        before,
        "the playlist must not move"
    );
    assert_eq!(harness.status().await["newest_sequence"], 999);
    // The segments the stall holds back do not exist yet.
    assert_eq!(
        harness.get("/live/demo/720p/1000.ts").await.status,
        StatusCode::NOT_FOUND
    );
    // The ladder is still served.
    assert_eq!(harness.master().await.variants.len(), 3);

    let cleared = harness.clear().await;
    assert_eq!(cleared["faults"], json!([]));
    assert_eq!(cleared["frozen_since"], Value::Null);
    let resumed = harness.media("720p").await;
    // Back on the wall clock: 1,005 complete, so 999 to 1004. Segment 1000 is file
    // 1000 mod L of the loop and follows 999 without a seam, so there is no discontinuity.
    assert_eq!(resumed.media_sequence, 999);
    assert!(discontinuities(&resumed).is_empty());
    assert_eq!(resumed.discontinuity_sequence, 0);
    assert_eq!(
        harness.get("/live/demo/720p/1000.ts").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn after_a_stall_is_cleared_a_restarted_origin_serves_the_same_playlists() {
    // RFC 8216 section 6.2.2 forbids a lower EXT-X-DISCONTINUITY-SEQUENCE on a later reload.
    // Faults live in memory, so whatever a cleared fault leaves behind must not show in the
    // playlists, or a restarted origin (or a second replica) would serve different ones.
    for looping in [None, Some(4), Some(16)] {
        let harness = match looping {
            Some(length) => Harness::with_source(Arc::new(Looping(length))),
            None => Harness::new(),
        };
        harness.fault(json!({"kind": "stall"})).await;
        harness.advance(seconds(10));
        harness.clear().await;
        harness.fault(json!({"kind": "end_list"})).await;
        harness.advance(seconds(9));
        harness.clear().await;
        for step in 0..20 {
            harness.advance(SignedDuration::from_millis(1_300 * step));
            let restarted = Origin::new(
                OriginConfig::builtin().unwrap(),
                harness.clock.clone(),
                match looping {
                    Some(length) => Arc::new(Looping(length)),
                    None => Arc::new(SyntheticSegments),
                },
            )
            .unwrap();
            for path in [MEDIA, "/live/demo/360p/index.m3u8"] {
                let request = Request::get(path).body(Body::empty()).unwrap();
                assert_eq!(
                    harness.get(path).await.text(),
                    send(restarted.router(), request).await.text(),
                    "{looping:?} step {step} {path}"
                );
            }
        }
    }
}

#[tokio::test]
async fn segments_of_a_cleared_long_stall_stay_available_for_their_playlist() {
    let harness = Harness::new();
    harness.fault(json!({"kind": "stall"})).await;
    harness.advance(seconds(300));
    let frozen = harness.media("720p").await;
    assert_eq!(frozen.media_sequence, 994);
    harness.clear().await;
    // RFC 8216 section 6.2.2: a segment removed from the playlist stays available for its
    // duration plus the playlist's. The frozen playlist listed 994 to 999 a moment ago.
    for sequence in [987, 994, 999] {
        let reply = harness.get(&format!("/live/demo/720p/{sequence}.ts")).await;
        assert_eq!(reply.status, StatusCode::OK, "{sequence}");
    }
    // 4 s + 6 x 4 s later they may go.
    harness.advance(seconds(27));
    assert_eq!(
        harness.get("/live/demo/720p/999.ts").await.status,
        StatusCode::OK
    );
    harness.advance(seconds(2));
    assert_eq!(
        harness.get("/live/demo/720p/999.ts").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn end_list_ends_the_stream_until_cleared() {
    let harness = Harness::new();
    harness.fault(json!({"kind": "end_list"})).await;
    harness.advance(seconds(8));
    let ended = harness.media("720p").await;
    assert!(ended.end_list);
    assert_eq!(ended.media_sequence, 994);

    harness.clear().await;
    let resumed = harness.media("720p").await;
    assert!(!resumed.end_list);
    assert_eq!(resumed.media_sequence, 996);
    assert!(discontinuities(&resumed).is_empty());
}

#[tokio::test]
async fn http_status_faults_answer_on_their_target_only() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "http_status", "target": "master", "status": 503}))
        .await;
    assert_eq!(
        harness.get("/live/demo/master.m3u8").await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(harness.get(MEDIA).await.status, StatusCode::OK);
    assert_eq!(
        harness.get("/live/demo/720p/999.ts").await.status,
        StatusCode::OK
    );
    harness.clear().await;

    harness
        .fault(
            json!({"kind": "http_status", "target": "media", "status": 404, "rendition": "720p"}),
        )
        .await;
    assert_eq!(harness.get(MEDIA).await.status, StatusCode::NOT_FOUND);
    assert_eq!(
        harness.get("/live/demo/360p/index.m3u8").await.status,
        StatusCode::OK
    );
    harness.clear().await;

    harness
        .fault(json!({"kind": "http_status", "target": "segment", "status": 500}))
        .await;
    harness
        .fault(json!({"kind": "http_status", "target": "segment", "status": 502}))
        .await;
    let reply = harness.get("/live/demo/540p/999.ts").await;
    assert_eq!(
        reply.status,
        StatusCode::BAD_GATEWAY,
        "the later fault on a slot replaces"
    );
    assert_eq!(
        harness.get("/live/demo/540p/index.m3u8").await.status,
        StatusCode::OK
    );
    assert_eq!(
        harness.status().await["faults"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn slow_segments_delay_the_segment_response_only() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "slow_segments", "delay": "3s", "rendition": "360p"}))
        .await;
    let started = tokio::time::Instant::now();
    let slow = harness.get("/live/demo/360p/999.ts").await;
    assert_eq!(slow.status, StatusCode::OK);
    assert!(started.elapsed() >= std::time::Duration::from_secs(3));

    let started = tokio::time::Instant::now();
    assert_eq!(
        harness.get("/live/demo/720p/999.ts").await.status,
        StatusCode::OK
    );
    assert_eq!(
        harness.get("/live/demo/360p/index.m3u8").await.status,
        StatusCode::OK
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[tokio::test]
async fn drop_rendition_leaves_a_rendition_out_of_the_ladder() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "drop_rendition", "rendition": "540p"}))
        .await;
    let ladder: Vec<String> = harness
        .master()
        .await
        .variants
        .into_iter()
        .map(|variant| variant.uri)
        .collect();
    assert_eq!(ladder, ["720p/index.m3u8", "360p/index.m3u8"]);
    // The packager dropped it from the ladder; its playlist still answers.
    assert_eq!(
        harness.get("/live/demo/540p/index.m3u8").await.status,
        StatusCode::OK
    );

    harness
        .fault(json!({"kind": "drop_rendition", "rendition": "720p"}))
        .await;
    assert_eq!(harness.master().await.variants.len(), 1);
    let refused = harness
        .refused(json!({"kind": "drop_rendition", "rendition": "360p"}))
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused.text().contains("last rendition"),
        "{}",
        refused.text()
    );
}

#[tokio::test]
async fn a_sequence_jump_renumbers_segments_without_moving_their_times() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "sequence_jump", "by": 1000}))
        .await;
    let forward = harness.media("720p").await;
    assert_eq!(forward.media_sequence, 1_994);
    assert_eq!(forward.segments[0].program_date_time, Some(start_of(994)));
    assert_eq!(forward.segments[5].uri, "1999.ts");
    let segment = harness.get("/live/demo/720p/1999.ts").await;
    assert_eq!(segment.status, StatusCode::OK);
    assert!(segment.body[4..].starts_with(b"stonefly-testorigin demo/720p/999"));
    assert_eq!(
        harness.get("/live/demo/720p/999.ts").await.status,
        StatusCode::NOT_FOUND
    );

    harness
        .fault(json!({"kind": "sequence_jump", "by": -500}))
        .await;
    let backward = harness.media("720p").await;
    assert_eq!(backward.media_sequence, 494);
    assert_eq!(
        harness.get("/live/demo/720p/499.ts").await.status,
        StatusCode::OK
    );

    // Numbers cannot go below zero.
    let refused = harness
        .refused(json!({"kind": "sequence_jump", "by": -995}))
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);

    harness.clear().await;
    assert_eq!(harness.media("720p").await.media_sequence, 994);
}

#[tokio::test]
async fn pdt_skew_shifts_program_date_time_either_way() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "pdt_skew", "by": "30s"}))
        .await;
    let ahead = harness.media("720p").await;
    assert_eq!(
        ahead.segments[0].program_date_time,
        Some(start_of(994).checked_add(seconds(30)).unwrap())
    );
    harness
        .fault(json!({"kind": "pdt_skew", "by": "-2s"}))
        .await;
    let behind = harness.media("720p").await;
    assert_eq!(
        behind.segments[0].program_date_time,
        Some(start_of(994).checked_sub(seconds(2)).unwrap())
    );
    assert_eq!(behind.media_sequence, 994, "skew does not renumber");
}

/// How far each listed segment's program date time is from where the timeline puts it, in
/// whole seconds.
fn skews(media: &MediaPlaylist) -> Vec<i64> {
    (0..media.segments.len())
        .map(|index| {
            let sequence = i64::try_from(media.sequence_of(index)).unwrap();
            media.segments[index]
                .program_date_time
                .unwrap()
                .duration_since(start_of(sequence))
                .as_secs()
        })
        .collect()
}

#[tokio::test]
async fn a_signalled_pdt_skew_steps_the_clock_at_the_next_segment_and_says_so() {
    let harness = Harness::new();
    let before = harness.get(MEDIA).await.body;
    let status = harness
        .fault(json!({"kind": "pdt_skew", "by": "-60s", "discontinuity": true}))
        .await;
    assert_eq!(status["faults"][0]["discontinuity"], json!(true));
    // Segment 1000 is being produced: nothing already listed changes.
    assert_eq!(harness.get(MEDIA).await.body, before);

    harness.advance(seconds(4));
    let stepped = harness.media("720p").await;
    assert_eq!(stepped.media_sequence, 995);
    assert_eq!(discontinuities(&stepped), [1000]);
    assert_eq!(skews(&stepped), [0, 0, 0, 0, 0, -60]);
    assert_eq!(stepped.discontinuity_sequence, 0);
    for uri in uris(&stepped) {
        let segment = harness.get(&format!("/live/demo/720p/{uri}")).await;
        assert_eq!(segment.status, StatusCode::OK, "{uri}");
    }

    // Once the step leaves the playlist, the discontinuity sequence counts it.
    harness.advance(seconds(24));
    let later = harness.media("720p").await;
    assert_eq!(later.media_sequence, 1001);
    assert!(discontinuities(&later).is_empty());
    assert_eq!(later.discontinuity_sequence, 1);
    assert_eq!(skews(&later), [-60; 6]);

    // Cleared, the encoder steps back the same way at the segment it is producing, 1007.
    harness.clear().await;
    harness.advance(seconds(4));
    let back = harness.media("720p").await;
    assert_eq!(discontinuities(&back), [1007]);
    assert_eq!(skews(&back), [-60, -60, -60, -60, -60, 0]);
    // Both steps stay counted: the one thing a cleared fault leaves behind.
    harness.advance(seconds(24));
    let after = harness.media("720p").await;
    assert_eq!(after.discontinuity_sequence, 2);
    assert!(discontinuities(&after).is_empty());
    assert_eq!(skews(&after), [0; 6]);
}

#[tokio::test]
async fn a_signalled_skew_replaced_or_undone_steps_back_only_what_it_stamped() {
    // Undone before its first segment completes, it stamped nothing and leaves nothing.
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "pdt_skew", "by": "-60s", "discontinuity": true}))
        .await;
    harness.clear().await;
    harness.advance(seconds(8));
    let untouched = harness.media("720p").await;
    assert!(discontinuities(&untouched).is_empty());
    assert_eq!(untouched.discontinuity_sequence, 0);
    assert_eq!(skews(&untouched), [0; 6]);

    // Replaced by an unsignalled skew, it steps back with a discontinuity at the segment being
    // produced (1001), and the unsignalled skew then relabels every listed segment.
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "pdt_skew", "by": "-60s", "discontinuity": true}))
        .await;
    harness.advance(seconds(4));
    harness
        .fault(json!({"kind": "pdt_skew", "by": "30s"}))
        .await;
    harness.advance(seconds(4));
    let replaced = harness.media("720p").await;
    assert_eq!(replaced.media_sequence, 996);
    assert_eq!(discontinuities(&replaced), [1000, 1001]);
    assert_eq!(skews(&replaced), [30, 30, 30, 30, -30, 30]);
}

#[tokio::test]
async fn a_signalled_step_on_a_wrap_of_looping_media_is_one_discontinuity() {
    // The loop restarts at multiples of 8, and 1000 is one: the step shares the wrap's tag and
    // is counted once with it.
    let harness = Harness::with_source(Arc::new(Looping(8)));
    harness
        .fault(json!({"kind": "pdt_skew", "by": "-60s", "discontinuity": true}))
        .await;
    harness.advance(seconds(4));
    let stepped = harness.media("720p").await;
    assert_eq!(discontinuities(&stepped), [1000]);
    assert_eq!(skews(&stepped), [0, 0, 0, 0, 0, -60]);
    harness.advance(seconds(24));
    let later = harness.media("720p").await;
    // Wraps at 8, 16, ..., 1000 before 1001: 125, the step among them.
    assert_eq!(later.discontinuity_sequence, 125);
    assert!(discontinuities(&later).is_empty());
}

#[tokio::test]
async fn require_token_refuses_requests_without_it() {
    let harness = Harness::new();
    let status = harness
        .fault(json!({"kind": "require_token", "token": "t0ken"}))
        .await;
    assert_eq!(status["faults"][0]["token"], "REDACTED");
    assert!(!status.to_string().contains("t0ken"));

    for path in [
        "/live/demo/master.m3u8",
        MEDIA,
        "/live/demo/720p/999.ts",
        "/live/demo/720p/index.m3u8?token=wrong",
        "/live/demo/720p/index.m3u8?tok=t0ken",
    ] {
        assert_eq!(
            harness.get(path).await.status,
            StatusCode::FORBIDDEN,
            "{path}"
        );
    }
    let wrong = harness
        .get_with(MEDIA, &[("authorization", "Bearer wrong")])
        .await;
    assert_eq!(wrong.status, StatusCode::FORBIDDEN);

    // A bearer token is the client's to send again; URIs stay bare.
    let bearer = harness
        .get_with(
            "/live/demo/master.m3u8",
            &[("authorization", "Bearer t0ken")],
        )
        .await;
    assert_eq!(bearer.status, StatusCode::OK);
    assert_eq!(
        as_multivariant(parse_clean(&bearer.body)).variants[0].uri,
        "720p/index.m3u8"
    );

    // A query token is carried onto the URIs, so a player that knows nothing of it follows.
    let master = harness.get("/live/demo/master.m3u8?token=t0ken").await;
    assert_eq!(master.status, StatusCode::OK);
    assert_eq!(
        as_multivariant(parse_clean(&master.body)).variants[0].uri,
        "720p/index.m3u8?token=t0ken"
    );
    let media = harness.get("/live/demo/720p/index.m3u8?token=t0ken").await;
    assert_eq!(
        uris(&as_media(parse_clean(&media.body)))[5],
        "999.ts?token=t0ken"
    );
    assert_eq!(
        harness
            .get("/live/demo/720p/999.ts?token=t0ken")
            .await
            .status,
        StatusCode::OK
    );
    let both = harness.get("/live/demo/720p/999.ts?a=1&token=t0ken").await;
    assert_eq!(both.status, StatusCode::OK);
}

#[tokio::test]
async fn stale_cache_serves_the_playlist_as_of_its_latest_fill() {
    let harness = Harness::new();
    // Applied at 4,001 s after the epoch: the cache fills now, then at every multiple of 8 s
    // after the epoch.
    harness
        .fault(json!({"kind": "stale_cache", "ttl": "8s"}))
        .await;
    let fresh = harness.get(MEDIA).await;
    assert_eq!(fresh.header(header::AGE), Some("0"));
    assert_eq!(as_media(parse_clean(&fresh.body)).media_sequence, 994);

    harness.advance(seconds(6));
    let stale = harness.get(MEDIA).await;
    assert_eq!(stale.header(header::AGE), Some("6"));
    assert_eq!(as_media(parse_clean(&stale.body)).media_sequence, 994);
    // However many clients ask, at one instant they all get the same copy.
    for rendition in ["720p", "540p", "360p", "720p"] {
        let reply = harness
            .get(&format!("/live/demo/{rendition}/index.m3u8"))
            .await;
        assert_eq!(reply.header(header::AGE), Some("6"));
        assert_eq!(as_media(parse_clean(&reply.body)).media_sequence, 994);
    }

    // 4,008 s: a fill, so the copy is the playlist of 4,008 s.
    harness.advance(seconds(1));
    let refilled = harness.get(MEDIA).await;
    assert_eq!(refilled.header(header::AGE), Some("0"));
    assert_eq!(as_media(parse_clean(&refilled.body)).media_sequence, 996);
    harness.advance(SignedDuration::from_millis(7_999));
    let aged = harness.get(MEDIA).await;
    assert_eq!(aged.header(header::AGE), Some("7"));
    assert_eq!(as_media(parse_clean(&aged.body)).media_sequence, 996);

    // Every segment a cached copy lists is still served.
    for uri in uris(&as_media(parse_clean(&aged.body))) {
        let segment = harness.get(&format!("/live/demo/720p/{uri}")).await;
        assert_eq!(segment.status, StatusCode::OK, "{uri}");
    }

    // Cleared, the playlist is fresh again and carries no Age.
    harness.clear().await;
    let cleared = harness.get(MEDIA).await;
    assert_eq!(cleared.header(header::AGE), None);
    // 4,015.999 s: 1,003 complete, so 997 to 1,002.
    assert_eq!(as_media(parse_clean(&cleared.body)).media_sequence, 997);
}

#[tokio::test]
async fn under_stale_cache_the_newest_segment_never_goes_back() {
    let harness = Harness::new();
    let mut newest: std::collections::HashMap<&str, u64> = std::collections::HashMap::new();
    let mut check = async |harness: &Harness, step: u64| {
        for rendition in ["720p", "540p", "360p"] {
            let media = harness.media(rendition).await;
            let now = media.newest_sequence().unwrap();
            let before = newest.insert(rendition, now).unwrap_or(0);
            assert!(
                now >= before,
                "step {step} {rendition}: {before} then {now}"
            );
        }
    };
    for step in 0..400u64 {
        // Steps of 0.3 s to 2.9 s, so polls land everywhere in a fill period.
        harness.advance(SignedDuration::from_millis(
            i64::try_from(300 + (step * 700) % 2_700).unwrap(),
        ));
        let change = match step {
            10 => Some(json!({"kind": "stale_cache", "ttl": "9s"})),
            150 => Some(json!({"kind": "stall"})),
            200 => Some(json!({"kind": "stale_cache", "ttl": "20s"})),
            300 => Some(json!({"kind": "stale_cache", "ttl": "24s"})),
            _ => None,
        };
        if let Some(fault) = change {
            harness.fault(fault).await;
        }
        if step == 250 {
            harness.clear().await;
        }
        check(&harness, step).await;
    }
}

#[tokio::test]
async fn stale_cache_is_the_same_on_every_replica_whoever_polls_it() {
    let busy = Harness::new();
    let idle = Harness::new();
    for harness in [&busy, &idle] {
        harness
            .fault(json!({"kind": "stale_cache", "ttl": "10s"}))
            .await;
    }
    for step in 0..60 {
        busy.advance(SignedDuration::from_millis(700));
        idle.advance(SignedDuration::from_millis(700));
        // One origin is polled ten times a step, the other once every fifth step.
        for _ in 0..10 {
            busy.get(MEDIA).await;
        }
        if step % 5 == 0 {
            let (a, b) = (busy.get(MEDIA).await, idle.get(MEDIA).await);
            assert_eq!(a.text(), b.text(), "step {step}");
            assert_eq!(a.header(header::AGE), b.header(header::AGE), "step {step}");
        }
    }
}

#[tokio::test]
async fn after_a_negative_jump_a_stale_cache_never_clips_the_window() {
    // Early in the stream: 8 segments complete, the window lists 2 to 7.
    let clock = Arc::new(FixedClock::at(start_of(8).checked_add(seconds(1)).unwrap()));
    let origin = Origin::new(
        OriginConfig::builtin().unwrap(),
        clock.clone(),
        Arc::new(SyntheticSegments),
    )
    .unwrap();
    let harness = Harness { clock, origin };
    harness
        .fault(json!({"kind": "sequence_jump", "by": -2}))
        .await;
    harness
        .fault(json!({"kind": "stale_cache", "ttl": "24s"}))
        .await;
    let refused = harness
        .refused(json!({"kind": "sequence_jump", "by": -3}))
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    for step in 0..40 {
        harness.advance(SignedDuration::from_millis(1_100));
        let media = harness.media("720p").await;
        assert_eq!(media.segments.len(), 6, "step {step}");
    }
}

#[tokio::test]
async fn faults_combine_and_clear_together() {
    let harness = Harness::new();
    harness.fault(json!({"kind": "stall"})).await;
    harness
        .fault(json!({"kind": "pdt_skew", "by": "10s"}))
        .await;
    harness
        .fault(json!({"kind": "require_token", "token": "abc"}))
        .await;
    harness.advance(seconds(12));
    let media = harness
        .get_with(MEDIA, &[("authorization", "Bearer abc")])
        .await;
    let media = as_media(parse_clean(&media.body));
    assert_eq!(media.media_sequence, 994);
    assert_eq!(
        media.segments[0].program_date_time,
        Some(start_of(994).checked_add(seconds(10)).unwrap())
    );
    let cleared = harness.clear().await;
    assert_eq!(cleared["faults"], json!([]));
    assert_eq!(harness.media("720p").await.media_sequence, 997);
}

#[tokio::test]
async fn a_stall_on_one_rendition_holds_that_playlist_only() {
    let harness = Harness::new();
    let status = harness
        .fault(json!({"kind": "stall", "rendition": "540p"}))
        .await;
    assert_eq!(status["frozen_since"], Value::Null);
    assert_eq!(
        status["frozen_renditions"]["540p"],
        json!("2026-01-01T01:06:41Z")
    );
    harness.advance(seconds(20));
    assert_eq!(harness.media("540p").await.media_sequence, 994);
    assert_eq!(harness.media("720p").await.media_sequence, 999);
    assert_eq!(
        harness.get("/live/demo/540p/1000.ts").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness.get("/live/demo/720p/1000.ts").await.status,
        StatusCode::OK
    );
    // A stall of every rendition on top keeps the earlier start for 540p.
    harness.fault(json!({"kind": "stall"})).await;
    harness.advance(seconds(8));
    assert_eq!(harness.media("540p").await.media_sequence, 994);
    assert_eq!(harness.media("720p").await.media_sequence, 999);
    let cleared = harness.clear().await;
    assert_eq!(cleared.get("frozen_renditions"), None);
    assert_eq!(harness.media("540p").await.media_sequence, 1_001);
}

#[tokio::test]
async fn a_drift_slows_the_timeline_but_not_the_declared_durations() {
    let harness = Harness::new();
    harness.fault(json!({"kind": "drift", "rate": 0.5})).await;
    // 40 s of wall clock is 20 s of stream: 1,005 segments complete, newest 1,004.
    harness.advance(seconds(40));
    let media = harness.media("720p").await;
    assert_eq!(media.newest_sequence(), Some(1_004));
    for (index, segment) in media.segments.iter().enumerate() {
        assert_eq!(segment.duration, 4.0);
        let sequence = i64::try_from(media.sequence_of(index)).unwrap();
        assert_eq!(segment.program_date_time, Some(start_of(sequence)));
    }
    // So the live edge (the end of segment 1,004) is now 20 s behind the clock.
    assert_eq!(
        harness.status().await["newest_sequence"],
        json!(1_004),
        "the status reports what the origin produced"
    );
    assert_eq!(
        harness.get("/live/demo/720p/1005.ts").await.status,
        StatusCode::NOT_FOUND
    );
    // A second drift continues from where the first left the stream: no jump.
    harness.fault(json!({"kind": "drift", "rate": 0.25})).await;
    assert_eq!(harness.media("720p").await.newest_sequence(), Some(1_004));
    harness.advance(seconds(16));
    assert_eq!(harness.media("720p").await.newest_sequence(), Some(1_005));
    // Cleared, the timeline is the wall clock again: 1,014 complete.
    harness.clear().await;
    assert_eq!(harness.media("720p").await.newest_sequence(), Some(1_013));
}

#[tokio::test]
async fn segments_a_drift_listed_stay_available_after_the_catch_up() {
    // Clearing a drift takes the whole drifted window out of the playlist at once. RFC 8216
    // section 6.2.2 keeps each removed segment available for its duration plus the
    // playlist's, for a client (or a cache) still holding the playlist from before.
    let harness = Harness::new();
    harness.fault(json!({"kind": "drift", "rate": 0.25})).await;
    // 80 s at a quarter speed: the stream stands at 4,021 s, 1,005 segments complete.
    harness.advance(seconds(80));
    let drifted = harness.media("720p").await;
    assert_eq!(drifted.media_sequence, 999);
    harness.clear().await;
    // 4,081 s on the wall clock: 1,020 complete.
    assert_eq!(harness.media("720p").await.media_sequence, 1_014);
    harness.advance(seconds(27));
    for uri in uris(&drifted) {
        let segment = harness.get(&format!("/live/demo/720p/{uri}")).await;
        assert_eq!(segment.status, StatusCode::OK, "{uri}");
    }
    // 4 s + 6 x 4 s after the clear they may go.
    harness.advance(seconds(2));
    assert_eq!(
        harness.get("/live/demo/720p/1004.ts").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn replacing_or_clearing_a_drift_never_moves_a_frozen_playlist() {
    // A stall holds the playlist as the stream stood when it began. A drift replaced or
    // cleared later changes the media clock from that moment on only: reading the frozen
    // instant through the new rate instead would move it back (segments vanish from the
    // frozen playlist and the newest ones it listed answer 404) or forwards.
    let harness = Harness::new();
    harness.fault(json!({"kind": "drift", "rate": 0.5})).await;
    // 20 s at half speed: the stream stands at 4,011 s, 1,002 segments complete.
    harness.advance(seconds(20));
    harness.fault(json!({"kind": "stall"})).await;
    let frozen = harness.get(MEDIA).await.text();
    assert_eq!(
        as_media(parse_clean(frozen.as_bytes())).newest_sequence(),
        Some(1_001)
    );

    harness.advance(seconds(20));
    harness.fault(json!({"kind": "drift", "rate": 0.25})).await;
    harness.advance(seconds(4));
    assert_eq!(harness.get(MEDIA).await.text(), frozen, "drift replaced");

    let reply = harness
        .control(Method::DELETE, "/control/streams/demo/faults/drift", None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    harness.advance(seconds(4));
    assert_eq!(harness.get(MEDIA).await.text(), frozen, "drift cleared");
    for uri in uris(&as_media(parse_clean(frozen.as_bytes()))) {
        let segment = harness.get(&format!("/live/demo/720p/{uri}")).await;
        assert_eq!(segment.status, StatusCode::OK, "{uri}");
    }

    // The stall cleared, the playlist is the wall clock's: 4,049 s, 1,012 complete.
    harness.clear().await;
    assert_eq!(harness.media("720p").await.newest_sequence(), Some(1_011));
}

#[tokio::test]
async fn replacing_or_clearing_a_drift_never_changes_a_cached_copy() {
    // A cached copy is the playlist as it stood at its fill, until the next fill.
    let harness = Harness::new();
    harness.fault(json!({"kind": "drift", "rate": 0.5})).await;
    // 14 s at half speed: the stream stands at 4,008 s, 1,002 segments complete.
    harness.advance(seconds(14));
    // Filled now, at 4,015 s; the next fill is at 4,032 s, a multiple of 24 s.
    harness
        .fault(json!({"kind": "stale_cache", "ttl": "24s"}))
        .await;
    let cached = harness.get(MEDIA).await.text();
    assert_eq!(
        as_media(parse_clean(cached.as_bytes())).newest_sequence(),
        Some(1_001)
    );

    harness.advance(seconds(6));
    harness.fault(json!({"kind": "drift", "rate": 0.25})).await;
    harness.advance(seconds(3));
    let replaced = harness.get(MEDIA).await;
    assert_eq!(replaced.text(), cached, "drift replaced");
    assert_eq!(replaced.header(header::AGE), Some("9"));

    harness
        .control(Method::DELETE, "/control/streams/demo/faults/drift", None)
        .await;
    harness.advance(seconds(3));
    let cleared = harness.get(MEDIA).await;
    assert_eq!(cleared.text(), cached, "drift cleared");
    assert_eq!(cleared.header(header::AGE), Some("12"));

    // The fill at 4,032 s shows the stream back on the wall clock: 1,008 complete.
    harness.advance(seconds(5));
    let refilled = harness.get(MEDIA).await;
    assert_eq!(refilled.header(header::AGE), Some("0"));
    assert_eq!(
        as_media(parse_clean(&refilled.body)).newest_sequence(),
        Some(1_007)
    );
}

#[tokio::test]
async fn a_change_at_the_instant_a_view_was_taken_does_not_reach_back_into_it() {
    // A test clock stands still between control calls, so several changes can share an
    // instant. A playlist frozen at it, or a cache filled as it began, shows the stream as
    // the changes before it left it.
    let frozen = Harness::new();
    frozen.fault(json!({"kind": "drift", "rate": 0.5})).await;
    frozen.advance(seconds(20));
    frozen.fault(json!({"kind": "stall"})).await;
    let held = frozen.get(MEDIA).await.text();
    frozen
        .control(Method::DELETE, "/control/streams/demo/faults/drift", None)
        .await;
    assert_eq!(frozen.get(MEDIA).await.text(), held);
    // And later: the stall still holds it where it stopped.
    frozen.advance(seconds(8));
    assert_eq!(frozen.get(MEDIA).await.text(), held);

    let cached = Harness::new();
    cached.fault(json!({"kind": "drift", "rate": 0.5})).await;
    cached
        .fault(json!({"kind": "stale_cache", "ttl": "8s"}))
        .await;
    // 4,008 s, a multiple of 8 s: a fill, as the instant begins. The stream stands at
    // 4,004.5 s, 1,001 segments complete.
    cached.advance(seconds(7));
    let filled = cached.get(MEDIA).await;
    assert_eq!(filled.header(header::AGE), Some("0"));
    assert_eq!(
        as_media(parse_clean(&filled.body)).newest_sequence(),
        Some(1_000)
    );
    cached
        .control(Method::DELETE, "/control/streams/demo/faults/drift", None)
        .await;
    assert_eq!(cached.get(MEDIA).await.text(), filled.text());
    // The next fill, at 4,016 s, has caught up: 1,004 complete.
    cached.advance(seconds(8));
    assert_eq!(cached.media("720p").await.newest_sequence(), Some(1_003));
}

#[tokio::test]
async fn a_jump_or_a_skew_relabels_a_held_playlist_without_moving_it() {
    // Sequence numbers and program date times are labels: replacing or clearing a jump or a
    // skew relabels a frozen (or cached) playlist at once, as it does a live one, and the
    // segments it lists stay the same ones and stay fetchable under their new numbers.
    let harness = Harness::new();
    harness.fault(json!({"kind": "stall"})).await;
    harness.advance(seconds(12));
    let starts = |media: &MediaPlaylist, skew: i64| -> Vec<Timestamp> {
        media
            .segments
            .iter()
            .map(|segment| {
                segment
                    .program_date_time
                    .unwrap()
                    .checked_sub(seconds(skew))
                    .unwrap()
            })
            .collect()
    };
    let frozen = harness.media("720p").await;
    let listed = starts(&frozen, 0);
    for (fault, offset, skew) in [
        (json!({"kind": "sequence_jump", "by": 1000}), 1_000, 0),
        (json!({"kind": "sequence_jump", "by": -500}), -500, 0),
        (json!({"kind": "pdt_skew", "by": "30s"}), -500, 30),
        (json!({"kind": "pdt_skew", "by": "-2s"}), -500, -2),
    ] {
        harness.fault(fault.clone()).await;
        harness.advance(seconds(4));
        let relabelled = harness.media("720p").await;
        assert_eq!(starts(&relabelled, skew), listed, "{fault}");
        assert_eq!(
            i64::try_from(relabelled.media_sequence).unwrap(),
            994 + offset,
            "{fault}"
        );
        for uri in uris(&relabelled) {
            let segment = harness.get(&format!("/live/demo/720p/{uri}")).await;
            assert_eq!(segment.status, StatusCode::OK, "{fault} {uri}");
        }
    }
    for kind in ["sequence_jump", "pdt_skew"] {
        harness
            .control(
                Method::DELETE,
                &format!("/control/streams/demo/faults/{kind}"),
                None,
            )
            .await;
    }
    assert_eq!(harness.media("720p").await, frozen);
}

#[tokio::test]
async fn a_playlist_two_freezes_hold_stays_put_when_one_of_them_ends() {
    // A playlist stays where it stopped first for as long as any freeze holds it, so the end
    // of one freeze never moves it on to the later start of another.
    let harness = Harness::new();
    let rendition = "/live/demo/540p/index.m3u8";
    harness
        .fault(json!({"kind": "stall", "rendition": "540p"}))
        .await;
    harness.advance(seconds(8));
    harness.fault(json!({"kind": "end_list"})).await;
    harness.advance(seconds(8));
    let reply = harness
        .control(Method::DELETE, "/control/streams/demo/faults/stall", None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    // Frozen at 4,001 s by its stall, then held by the end of the stream from 4,009 s.
    assert_eq!(
        reply.json()["frozen_renditions"]["540p"],
        json!("2026-01-01T01:06:41Z")
    );
    let ended = as_media(parse_clean(&harness.get(rendition).await.body));
    assert!(ended.end_list);
    assert_eq!(ended.media_sequence, 994);
    assert_eq!(harness.media("720p").await.media_sequence, 996);

    // The other way round: the stream ends at 4,017 s, then a stall on 540p at 4,025 s.
    harness.clear().await;
    harness.fault(json!({"kind": "end_list"})).await;
    harness.advance(seconds(8));
    harness
        .fault(json!({"kind": "stall", "rendition": "540p"}))
        .await;
    harness.advance(seconds(8));
    let reply = harness
        .control(
            Method::DELETE,
            "/control/streams/demo/faults/end_list",
            None,
        )
        .await;
    assert_eq!(
        reply.json()["frozen_renditions"]["540p"],
        json!("2026-01-01T01:06:57Z")
    );
    let stalled = as_media(parse_clean(&harness.get(rendition).await.body));
    assert!(!stalled.end_list);
    assert_eq!(stalled.media_sequence, 998);
    // 4,033 s on the wall clock for the others: 1,008 complete.
    assert_eq!(harness.media("720p").await.media_sequence, 1_002);
}

#[tokio::test]
async fn a_gap_marks_the_segments_produced_while_it_is_in_force() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "gap", "rendition": "720p"}))
        .await;
    harness.advance(seconds(12));
    let media = harness.media("720p").await;
    let gaps: Vec<u64> = (0..media.segments.len())
        .filter(|index| media.segments[*index].gap)
        .map(|index| media.sequence_of(index))
        .collect();
    // Segment 1,000 was being recorded when the gap began.
    assert_eq!(gaps, [1_000, 1_001, 1_002]);
    assert_eq!(
        harness.get("/live/demo/720p/1001.ts").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness.get("/live/demo/720p/999.ts").await.status,
        StatusCode::OK
    );
    // Other renditions are whole.
    assert!(
        harness
            .media("360p")
            .await
            .segments
            .iter()
            .all(|segment| !segment.gap)
    );
    assert_eq!(
        harness.get("/live/demo/360p/1001.ts").await.status,
        StatusCode::OK
    );
    harness.clear().await;
    assert!(
        harness
            .media("720p")
            .await
            .segments
            .iter()
            .all(|segment| !segment.gap)
    );
}

#[tokio::test]
async fn an_irregular_cadence_declares_uneven_durations_that_keep_time() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "irregular_cadence", "spread": "1.2s"}))
        .await;
    harness.advance(seconds(24));
    let media = harness.media("720p").await;
    let declared: Vec<(u64, f64)> = (0..media.segments.len())
        .map(|index| (media.sequence_of(index), media.segments[index].duration))
        .collect();
    // From segment 1,000 on: one short (multiples of 3) and two long in every three.
    assert_eq!(
        declared,
        [
            (1_000, 4.4),
            (1_001, 4.4),
            (1_002, 3.2),
            (1_003, 4.4),
            (1_004, 4.4),
            (1_005, 3.2)
        ]
    );
    // Program date times keep the cadence.
    assert_eq!(media.segments[5].program_date_time, Some(start_of(1_005)));
    harness.clear().await;
    assert!(
        harness
            .media("720p")
            .await
            .segments
            .iter()
            .all(|segment| segment.duration == 4.0)
    );
}

#[tokio::test]
async fn a_fault_applied_during_a_freeze_shapes_only_what_is_produced_after_it() {
    // A freeze holds what the playlists show, not what the stream produces: the segments
    // completed while it held them predate a gap or a cadence applied later, and come back
    // whole once it ends. Stream-wide freezes and a stall of the rendition itself alike.
    let freezes = [
        (json!({"kind": "stall"}), "stall"),
        (json!({"kind": "end_list"}), "end_list"),
        (json!({"kind": "stall", "rendition": "720p"}), "stall"),
    ];
    for (freeze, kind) in freezes {
        let harness = Harness::new();
        // Frozen at 4,001 s, with 999 the newest segment listed.
        harness.fault(freeze.clone()).await;
        let frozen = harness.get(MEDIA).await.body;
        // At 4,013 s, 1,000 to 1,002 are complete and 1,003 is being recorded.
        harness.advance(seconds(12));
        harness
            .fault(json!({"kind": "gap", "rendition": "720p"}))
            .await;
        harness
            .fault(json!({"kind": "irregular_cadence", "spread": "1.2s", "rendition": "360p"}))
            .await;
        assert_eq!(harness.get(MEDIA).await.body, frozen, "{freeze}");

        harness.advance(seconds(8));
        let reply = harness
            .control(
                Method::DELETE,
                &format!("/control/streams/demo/faults/{kind}"),
                None,
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        // At 4,021 s every playlist lists 999 to 1,004.
        let gapped = harness.media("720p").await;
        let gaps: Vec<u64> = (0..gapped.segments.len())
            .filter(|index| gapped.segments[*index].gap)
            .map(|index| gapped.sequence_of(index))
            .collect();
        assert_eq!(gaps, [1_003, 1_004], "{freeze}");
        for (sequence, status) in [
            (1_000, StatusCode::OK),
            (1_002, StatusCode::OK),
            (1_003, StatusCode::NOT_FOUND),
        ] {
            let reply = harness.get(&format!("/live/demo/720p/{sequence}.ts")).await;
            assert_eq!(reply.status, status, "{freeze} {sequence}");
        }
        let uneven = harness.media("360p").await;
        let declared: Vec<(u64, f64)> = (0..uneven.segments.len())
            .map(|index| (uneven.sequence_of(index), uneven.segments[index].duration))
            .collect();
        assert_eq!(
            declared,
            [
                (999, 4.0),
                (1_000, 4.0),
                (1_001, 4.0),
                (1_002, 4.0),
                (1_003, 4.4),
                (1_004, 4.4)
            ],
            "{freeze}"
        );
    }
}

#[tokio::test]
async fn an_inflated_target_changes_the_declared_target_duration_and_nothing_else() {
    let harness = Harness::new();
    let before = harness.media("720p").await;
    assert_eq!(before.target_duration, 4);
    harness
        .fault(json!({"kind": "inflated_target", "target_duration": 12}))
        .await;
    // Clean (every EXTINF still rounds to at most the target), on every rendition, with the
    // same segments as before: six of 4 s, 24 s, under three target durations of 12.
    for rendition in ["720p", "540p", "360p"] {
        let media = harness.media(rendition).await;
        assert_eq!(media.target_duration, 12, "{rendition}");
        assert_eq!(media.segments.len(), before.segments.len());
        assert!(media.segments.iter().all(|segment| segment.duration == 4.0));
    }
    assert_eq!(harness.media("720p").await.segments, before.segments);
    // The status keeps the stream's own target duration and lists the fault.
    let status = harness.status().await;
    assert_eq!(status["target_duration"], 4);
    assert_eq!(status["faults"][0]["kind"], "inflated_target");
    assert_eq!(status["faults"][0]["target_duration"], 12);

    // A target below the segments wins while both are in force.
    harness
        .fault(json!({"kind": "malformed_playlist", "defect": "extinf_over_target"}))
        .await;
    let reply = harness.get(MEDIA).await;
    let parsed = hls::parse(&reply.body).unwrap();
    let Playlist::Media(media) = parsed.playlist else {
        panic!("not a media playlist");
    };
    assert_eq!(media.target_duration, 3);

    // One in force at a time, refused at or below the stream's own, and gone once cleared.
    harness.clear().await;
    harness
        .fault(json!({"kind": "inflated_target", "target_duration": 8}))
        .await;
    let status = harness
        .fault(json!({"kind": "inflated_target", "target_duration": 6}))
        .await;
    assert_eq!(status["faults"].as_array().unwrap().len(), 1, "{status}");
    assert_eq!(harness.media("720p").await.target_duration, 6);
    let refused = harness
        .refused(json!({"kind": "inflated_target", "target_duration": 4}))
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(harness.media("720p").await.target_duration, 6);
    harness.clear().await;
    assert_eq!(harness.media("720p").await.target_duration, 4);
}

#[tokio::test]
async fn malformed_playlists_break_the_way_their_defect_says() {
    let harness = Harness::new();
    let read = async |harness: &Harness| {
        let reply = harness.get(MEDIA).await;
        assert_eq!(reply.status, StatusCode::OK);
        hls::parse(&reply.body)
    };

    harness
        .fault(json!({"kind": "malformed_playlist", "defect": "missing_target_duration"}))
        .await;
    let invalid = read(&harness).await.unwrap_err();
    assert_eq!(
        invalid.reason().unwrap().code,
        hls::DiagnosticCode::MissingTargetDuration
    );

    harness
        .fault(json!({"kind": "malformed_playlist", "defect": "truncated"}))
        .await;
    let invalid = read(&harness).await.unwrap_err();
    assert_eq!(
        invalid.reason().unwrap().code,
        hls::DiagnosticCode::NoSegments
    );

    harness
        .fault(json!({"kind": "malformed_playlist", "defect": "extinf_over_target"}))
        .await;
    let parsed = read(&harness).await.unwrap();
    assert_eq!(parsed.diagnostics.len(), 6, "{:?}", parsed.diagnostics);
    assert!(
        parsed
            .diagnostics
            .iter()
            .all(|finding| finding.code == hls::DiagnosticCode::SegmentExceedsTarget)
    );

    // Only media playlists, and only the rendition named when one is.
    harness.master().await;
    harness
        .fault(json!({"kind": "malformed_playlist", "defect": "truncated", "rendition": "540p"}))
        .await;
    harness.clear().await;
    harness
        .fault(json!({"kind": "malformed_playlist", "defect": "truncated", "rendition": "540p"}))
        .await;
    harness.media("720p").await;
    assert!(read(&harness).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_throttled_segment_starts_at_once_and_arrives_over_the_delay() {
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "slow_segments", "delay": "3s", "mode": "throttle"}))
        .await;
    let started = tokio::time::Instant::now();
    let response = harness
        .origin
        .router()
        .oneshot(
            Request::get("/live/demo/720p/999.ts")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let head = started.elapsed();
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH],
        (1_400_000 / 188 * 188).to_string()
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let total = started.elapsed();
    assert_eq!(body.len(), 1_400_000 / 188 * 188);
    assert!(head < std::time::Duration::from_millis(1), "{head:?}");
    assert!(
        (std::time::Duration::from_secs(3)..std::time::Duration::from_millis(3_100))
            .contains(&total),
        "{total:?}"
    );
    // The same bytes as an unthrottled segment.
    harness.clear().await;
    assert_eq!(harness.get("/live/demo/720p/999.ts").await.body, body);
}

#[tokio::test]
async fn the_bearer_scheme_is_case_insensitive() {
    // RFC 7235 section 2.1: the authentication scheme is case-insensitive, and one or more
    // spaces separate it from the credentials.
    let harness = Harness::new();
    harness
        .fault(json!({"kind": "require_token", "token": "t0ken"}))
        .await;
    for value in [
        "Bearer t0ken",
        "bearer t0ken",
        "BEARER t0ken",
        "Bearer   t0ken",
    ] {
        let reply = harness.get_with(MEDIA, &[("authorization", value)]).await;
        assert_eq!(reply.status, StatusCode::OK, "{value}");
    }
    for value in ["Bearer", "Bearer ", "Basic t0ken", "Bearert0ken", "t0ken"] {
        let reply = harness.get_with(MEDIA, &[("authorization", value)]).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{value}");
    }
}

// --- control API ---------------------------------------------------------------------------

#[tokio::test]
async fn the_control_api_reports_and_refuses_with_reasons() {
    let harness = Harness::new();
    let listing = harness.control(Method::GET, "/control/streams", None).await;
    assert_eq!(listing.status, StatusCode::OK);
    let listing = listing.json();
    assert_eq!(listing[0]["stream"], "demo");
    assert_eq!(listing[0]["target_duration"], 4);
    assert_eq!(listing[0]["newest_sequence"], 999);
    assert_eq!(listing[0]["now"], "2026-01-01T01:06:41Z");
    assert_eq!(listing[0]["faults"], json!([]));

    let malformed = harness
        .control(Method::POST, "/control/streams/demo/faults", Some("{"))
        .await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
    assert!(malformed.json()["error"].is_string());

    let unknown = harness.refused(json!({"kind": "earthquake"})).await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);

    let out_of_range = harness
        .refused(json!({"kind": "http_status", "target": "media", "status": 200}))
        .await;
    assert_eq!(out_of_range.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        out_of_range.json()["error"]
            .as_str()
            .unwrap()
            .contains("400 to 599")
    );

    let no_stream = harness
        .control(
            Method::POST,
            "/control/streams/nope/faults",
            Some(r#"{"kind": "stall"}"#),
        )
        .await;
    assert_eq!(no_stream.status, StatusCode::NOT_FOUND);
    assert_eq!(
        harness
            .control(Method::DELETE, "/control/streams/nope/faults", None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    let untyped = send(
        harness.origin.control_router(),
        Request::post("/control/streams/demo/faults")
            .body(Body::from(r#"{"kind": "stall"}"#))
            .unwrap(),
    )
    .await;
    assert_eq!(untyped.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Nothing above changed the stream.
    assert_eq!(harness.status().await["faults"], json!([]));
}

#[tokio::test]
async fn one_kind_of_fault_can_be_cleared_alone() {
    let harness = Harness::new();
    harness.fault(json!({"kind": "stall"})).await;
    harness
        .fault(json!({"kind": "pdt_skew", "by": "10s"}))
        .await;
    harness
        .fault(
            json!({"kind": "http_status", "target": "media", "status": 503, "rendition": "720p"}),
        )
        .await;
    harness
        .fault(json!({"kind": "http_status", "target": "segment", "status": 404}))
        .await;
    harness.advance(seconds(12));

    let reply = harness
        .control(
            Method::DELETE,
            "/control/streams/demo/faults/http_status",
            None,
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let kinds: Vec<String> = reply.json()["faults"]
        .as_array()
        .unwrap()
        .iter()
        .map(|fault| fault["kind"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds, ["stall", "pdt_skew"]);
    // Still frozen, still skewed, no longer failing.
    let media = harness.media("720p").await;
    assert_eq!(media.media_sequence, 994);
    assert_eq!(
        media.segments[0].program_date_time,
        Some(start_of(994).checked_add(seconds(10)).unwrap())
    );

    let reply = harness
        .control(Method::DELETE, "/control/streams/demo/faults/stall", None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["frozen_since"], Value::Null);
    assert_eq!(harness.media("720p").await.media_sequence, 997);

    // Clearing a kind that is not in force changes nothing and still answers.
    let reply = harness
        .control(Method::DELETE, "/control/streams/demo/faults/stall", None)
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["faults"].as_array().unwrap().len(), 1);

    for (path, expected) in [
        ("/control/streams/demo/faults/earthquake", "earthquake"),
        ("/control/streams/nope/faults/stall", "nope"),
    ] {
        let reply = harness.control(Method::DELETE, path, None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert!(reply.text().contains(expected), "{}", reply.text());
    }
}

// --- zero diagnostics everywhere -----------------------------------------------------------

#[tokio::test]
async fn every_playlist_served_parses_with_zero_diagnostics() {
    let scenarios: Vec<Vec<Value>> = vec![
        vec![],
        vec![json!({"kind": "stall"})],
        vec![json!({"kind": "end_list"})],
        vec![json!({"kind": "drop_rendition", "rendition": "720p"})],
        vec![json!({"kind": "sequence_jump", "by": 123_456})],
        vec![json!({"kind": "sequence_jump", "by": -990})],
        vec![json!({"kind": "pdt_skew", "by": "-90s"})],
        vec![json!({"kind": "pdt_skew", "by": "-90s", "discontinuity": true})],
        vec![json!({"kind": "stale_cache", "ttl": "24s"})],
        vec![json!({"kind": "require_token", "token": "tok"})],
        vec![json!({"kind": "stall", "rendition": "540p"})],
        vec![json!({"kind": "drift", "rate": 0.3})],
        vec![json!({"kind": "gap"})],
        vec![json!({"kind": "irregular_cadence", "spread": "1.4s"})],
        vec![json!({"kind": "connection", "target": "segment", "mode": "reset"})],
        vec![
            json!({"kind": "stall"}),
            json!({"kind": "end_list"}),
            json!({"kind": "pdt_skew", "by": "1s"}),
            json!({"kind": "stale_cache", "ttl": "4s"}),
            json!({"kind": "pdt_skew", "by": "-5s", "discontinuity": true}),
            json!({"kind": "drift", "rate": 0.7}),
            json!({"kind": "gap", "rendition": "720p"}),
            json!({"kind": "irregular_cadence", "spread": "0.6s"}),
        ],
    ];
    for looping in [None, Some(3), Some(15)] {
        for scenario in &scenarios {
            let harness = match looping {
                Some(length) => Harness::with_source(Arc::new(Looping(length))),
                None => Harness::new(),
            };
            for fault in scenario {
                harness.fault(fault.clone()).await;
            }
            for step in 0..12 {
                // Odd steps so the clock lands inside segments as well as on their edges.
                harness.advance(SignedDuration::from_millis(1_700 * step));
                if step == 7 {
                    harness.clear().await;
                }
                for path in [
                    "/live/demo/master.m3u8?token=tok",
                    "/live/demo/720p/index.m3u8?token=tok",
                    "/live/demo/540p/index.m3u8?token=tok",
                    "/live/demo/360p/index.m3u8?token=tok",
                ] {
                    let reply = harness.get(path).await;
                    assert_eq!(reply.status, StatusCode::OK, "{scenario:?} {path}");
                    parse_clean(&reply.body);
                }
            }
        }
    }
}

// --- over TCP ------------------------------------------------------------------------------

async fn raw(address: std::net::SocketAddr, request: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

/// Sends `request` and reads until the server closes or `wait` passes: the bytes received,
/// and whether the server closed the connection.
async fn exchange(
    address: std::net::SocketAddr,
    request: &str,
    wait: std::time::Duration,
) -> (Vec<u8>, bool) {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut received = Vec::new();
    let closed = tokio::time::timeout(wait, async {
        let mut buffer = [0u8; 65_536];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => received.extend_from_slice(&buffer[..read]),
            }
        }
    })
    .await
    .is_ok();
    (received, closed)
}

#[tokio::test]
async fn connection_faults_break_the_connection_itself() {
    let clock = Arc::new(FixedClock::at(
        start_of(1_000).checked_add(seconds(1)).unwrap(),
    ));
    let origin = Origin::new(
        OriginConfig::builtin().unwrap(),
        clock,
        Arc::new(SyntheticSegments),
    )
    .unwrap();
    let running = RunningOrigin::start(origin.clone()).await.unwrap();
    let get = |path: &str| format!("GET {path} HTTP/1.1\r\nHost: origin\r\n\r\n");
    let apply = |json: Value| {
        origin
            .apply_fault("demo", serde_json::from_value(json).unwrap())
            .unwrap();
    };
    let wait = std::time::Duration::from_secs(5);

    // reset: the connection closes and not one byte of a response arrives.
    apply(json!({"kind": "connection", "target": "segment", "mode": "reset"}));
    let (received, closed) =
        exchange(running.media_addr(), &get("/live/demo/720p/999.ts"), wait).await;
    assert!(closed);
    assert!(
        received.is_empty(),
        "{}",
        String::from_utf8_lossy(&received)
    );
    // Playlists of the same stream are untouched.
    let (received, _) = exchange(
        running.media_addr(),
        "GET /live/demo/720p/index.m3u8 HTTP/1.1\r\nHost: origin\r\nConnection: close\r\n\r\n",
        wait,
    )
    .await;
    assert!(received.starts_with(b"HTTP/1.1 200"));

    // close_mid_body: the head declares the full length, half the body arrives, then the
    // connection closes.
    apply(json!({"kind": "connection", "target": "media", "mode": "close_mid_body"}));
    let (received, closed) = exchange(running.media_addr(), &get(MEDIA), wait).await;
    assert!(closed);
    let text = String::from_utf8_lossy(&received).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let declared: usize = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")
                .map(str::to_owned)
        })
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(body.len(), declared / 2, "{text}");
    assert!(body.starts_with("#EXTM3U"));

    // hang: nothing at all while the client waits.
    apply(json!({"kind": "connection", "target": "multivariant", "mode": "hang"}));
    let (received, closed) = exchange(
        running.media_addr(),
        &get("/live/demo/master.m3u8"),
        std::time::Duration::from_millis(300),
    )
    .await;
    assert!(!closed);
    assert!(received.is_empty());
}

#[tokio::test]
async fn a_running_origin_serves_media_and_control_on_their_own_ports() {
    let clock = Arc::new(FixedClock::at(start_of(10)));
    let origin = Origin::new(
        OriginConfig::builtin().unwrap(),
        clock,
        Arc::new(SyntheticSegments),
    )
    .unwrap();
    let running = RunningOrigin::start(origin).await.unwrap();
    assert_ne!(running.media_addr(), running.control_addr());
    assert!(running.media_url(MEDIA).starts_with("http://127.0.0.1:"));

    let health = raw(
        running.media_addr(),
        "GET /healthz HTTP/1.1\r\nHost: origin\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");

    let body = r#"{"kind": "stall"}"#;
    let applied = raw(
        running.control_addr(),
        &format!(
            "POST /control/streams/demo/faults HTTP/1.1\r\nHost: origin\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(applied.starts_with("HTTP/1.1 200"), "{applied}");

    // The control API is not on the media port, and media is not on the control port.
    let crossed = raw(
        running.media_addr(),
        "GET /control/streams HTTP/1.1\r\nHost: origin\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(crossed.starts_with("HTTP/1.1 404"), "{crossed}");
    let crossed = raw(
        running.control_addr(),
        "GET /live/demo/master.m3u8 HTTP/1.1\r\nHost: origin\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(crossed.starts_with("HTTP/1.1 404"), "{crossed}");

    running.stop().await.unwrap();
}
