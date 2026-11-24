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
async fn a_stall_freezes_the_playlists_and_resumes_after_a_discontinuity() {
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
    // Back on the wall clock: 1,005 complete, so 999 to 1004, with the seam marked.
    assert_eq!(resumed.media_sequence, 999);
    assert_eq!(discontinuities(&resumed), [1_000]);
    assert_eq!(resumed.discontinuity_sequence, 0);
    assert_eq!(
        harness.get("/live/demo/720p/1000.ts").await.status,
        StatusCode::OK
    );

    // Once the seam leaves the window, the discontinuity sequence counts it.
    harness.advance(seconds(8));
    let later = harness.media("540p").await;
    assert_eq!(later.media_sequence, 1_001);
    assert!(discontinuities(&later).is_empty());
    assert_eq!(later.discontinuity_sequence, 1);
}

#[tokio::test]
async fn a_seam_on_a_loop_wrap_counts_once() {
    let harness = Harness::with_source(Arc::new(Looping(4)));
    harness.fault(json!({"kind": "stall"})).await;
    harness.advance(seconds(4));
    harness.clear().await;
    // The stall held 999; the seam is at 1,000, which is also a wrap.
    let media = harness.media("720p").await;
    assert_eq!(discontinuities(&media), [996, 1_000]);
    harness.advance(seconds(24));
    let later = harness.media("720p").await;
    assert_eq!(later.media_sequence, 1_001);
    // Wraps 4 to 1,000: 250, with the seam on 1,000 not counted again.
    assert_eq!(later.discontinuity_sequence, 250);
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
    assert_eq!(discontinuities(&resumed), [1_000]);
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
async fn stale_cache_serves_the_previous_playlist_intermittently() {
    let harness = Harness::new();
    harness.fault(json!({"kind": "stale_cache"})).await;
    let mut seen = Vec::new();
    for _ in 0..4 {
        let reply = harness.get(MEDIA).await;
        let media = as_media(parse_clean(&reply.body));
        seen.push((
            media.media_sequence,
            reply.header(header::AGE).map(str::to_owned),
        ));
    }
    assert_eq!(
        seen,
        [
            (994, None),
            (993, Some("4".to_owned())),
            (994, None),
            (993, Some("4".to_owned())),
        ]
    );
    // Each rendition counts its own requests.
    assert_eq!(harness.media("360p").await.media_sequence, 994);

    // Every request, two segments behind; what a stale copy lists is still served.
    harness
        .fault(json!({"kind": "stale_cache", "every": 1, "behind": 2}))
        .await;
    let reply = harness.get(MEDIA).await;
    assert_eq!(reply.header(header::AGE), Some("8"));
    let stale = as_media(parse_clean(&reply.body));
    assert_eq!(stale.media_sequence, 992);
    for uri in uris(&stale) {
        let segment = harness.get(&format!("/live/demo/720p/{uri}")).await;
        assert_eq!(segment.status, StatusCode::OK, "{uri}");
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
        vec![json!({"kind": "stale_cache", "every": 1, "behind": 6})],
        vec![json!({"kind": "require_token", "token": "tok"})],
        vec![
            json!({"kind": "stall"}),
            json!({"kind": "end_list"}),
            json!({"kind": "pdt_skew", "by": "1s"}),
            json!({"kind": "stale_cache", "every": 1, "behind": 1}),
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
