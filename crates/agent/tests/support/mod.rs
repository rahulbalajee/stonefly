//! Shared by the agent's integration tests: a wall clock that follows paused tokio time, the
//! fake origin served in process through the session's HTTP port (no sockets, so paused time
//! is safe), and assignments.

#![allow(dead_code, reason = "each test binary uses part of the support")]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use bytes::Bytes;
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use stonefly_agent_core::http::Http;
use stonefly_agent_core::sink::{Item, Observed};
use stonefly_application::ports::Clock;
use stonefly_domain::probe::{FailureKind, FetchFailure};
use stonefly_infra_http::{
    Fetch, FetchRecord, FetchRequest, Limits, Redaction, RequestKind, ResponseRecord,
};
use stonefly_protocol::{
    Assignment, Credential, ProbeSettings, RenditionSelection, Sampling, Source,
};
use stonefly_testkit::origin::{Origin, OriginConfig, SyntheticSegments};
use tower::ServiceExt;
use uuid::Uuid;

/// 2027-01-15T08:00:00Z: a whole number of 1 s and 4 s segments after the origin's epoch, so
/// segment boundaries fall on whole seconds of the test.
pub(crate) const START: Timestamp = Timestamp::constant(1_800_000_000, 0);

/// The wall clock of paused tokio time: [`START`] plus the time the test has slept.
#[derive(Debug, Clone)]
pub(crate) struct PausedClock {
    start: tokio::time::Instant,
}

impl PausedClock {
    pub(crate) fn new() -> Self {
        Self {
            start: tokio::time::Instant::now(),
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

impl Clock for PausedClock {
    fn now(&self) -> Timestamp {
        START
            .checked_add(SignedDuration::try_from(self.start.elapsed()).unwrap())
            .unwrap()
    }
}

/// One request the fake HTTP served: when (since the test started), the path and query, and
/// the body it answered.
#[derive(Debug, Clone)]
pub(crate) struct Served {
    pub(crate) at: Duration,
    pub(crate) path: String,
    pub(crate) status: u16,
    pub(crate) body: Bytes,
}

/// The origin's media routes behind the session's HTTP port. Credentials are not applied:
/// tests of credentials use the real fetcher.
pub(crate) struct OriginHttp {
    router: Router,
    clock: PausedClock,
    pub(crate) served: Mutex<Vec<Served>>,
}

impl OriginHttp {
    pub(crate) fn new(origin: &Origin, clock: PausedClock) -> Self {
        Self {
            router: origin.router(),
            clock,
            served: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn served(&self) -> Vec<Served> {
        self.served.lock().unwrap().clone()
    }
}

#[async_trait]
impl Http for OriginHttp {
    async fn fetch(&self, request: &FetchRequest) -> Fetch {
        let started_at = self.clock.now();
        let start = tokio::time::Instant::now();
        let url = request.url();
        let path = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let response = self
            .router
            .clone()
            .oneshot(Request::get(&path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let elapsed = SignedDuration::try_from(start.elapsed()).unwrap();
        self.served.lock().unwrap().push(Served {
            at: self.clock.elapsed(),
            path,
            status: status.as_u16(),
            body: body.clone(),
        });
        let record = FetchRecord {
            started_at,
            kind: request.kind(),
            url: Redaction::new().url(url),
            redirects: Vec::new(),
            elapsed,
            response: Some(ResponseRecord {
                status: status.as_u16(),
                server_ip: None,
                headers: Vec::new(),
                time_to_first_byte: elapsed,
                bytes: u64::try_from(body.len()).unwrap(),
            }),
        };
        let outcome = if !status.is_success() {
            Err(FetchFailure::new(
                FailureKind::HttpStatus(status.as_u16()),
                "",
            ))
        } else if request.kind() == RequestKind::Segment {
            Ok(Bytes::new())
        } else {
            Ok(body)
        };
        Fetch::new(record, outcome, url.clone())
    }

    fn limits(&self) -> Limits {
        Limits::default()
    }
}

/// An origin with one stream, `demo`, of three renditions (720p, 540p, 360p) and segments of
/// `segment` seconds, on `clock`, serving synthetic segments.
pub(crate) fn origin(segment: u64, clock: &PausedClock) -> Origin {
    let config = OriginConfig::from_json(&format!(
        r#"{{"streams": [{{
            "name": "demo", "segment_duration": "{segment}s", "window": 6,
            "renditions": [
                {{"name": "720p", "bandwidth": 2800000, "resolution": "1280x720", "codecs": "avc1.64001f,mp4a.40.2"}},
                {{"name": "540p", "bandwidth": 1500000, "resolution": "960x540", "codecs": "avc1.64001f,mp4a.40.2"}},
                {{"name": "360p", "bandwidth": 800000, "resolution": "640x360", "codecs": "avc1.4d401e,mp4a.40.2"}}
            ]
        }}]}}"#
    ))
    .unwrap();
    Origin::new(config, Arc::new(clock.clone()), Arc::new(SyntheticSegments)).unwrap()
}

pub(crate) fn profile(kind: &str) -> ProbeSettings {
    let minute = SignedDuration::from_mins(1);
    match kind {
        "light" => ProbeSettings {
            profile: "light".to_owned(),
            renditions: RenditionSelection::TopAndBottom,
            sampling: Sampling::LowestEvery { every: minute },
        },
        "standard" => ProbeSettings {
            profile: "standard".to_owned(),
            renditions: RenditionSelection::All,
            sampling: Sampling::EachRenditionEvery { every: minute },
        },
        "full" => ProbeSettings {
            profile: "full".to_owned(),
            renditions: RenditionSelection::All,
            sampling: Sampling::EveryNewSegment {},
        },
        other => panic!("no profile {other}"),
    }
}

pub(crate) fn assignment(
    url: &str,
    probe: ProbeSettings,
    credential: Option<Credential>,
    hosts: &[&str],
) -> Assignment {
    Assignment {
        endpoint_id: Uuid::from_u128(0xe1),
        channel_id: Uuid::from_u128(0xc1),
        generation: 3,
        config_version: "1.0.standard".to_owned(),
        format: "hls".to_owned(),
        source: Source::Static {
            url: url.to_owned(),
        },
        credential,
        allowed_hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
        probe,
    }
}

/// The polls and samples among what a session emitted.
pub(crate) fn split(
    observed: &[Observed],
) -> (Vec<stonefly_protocol::Poll>, Vec<stonefly_protocol::Sample>) {
    let mut polls = Vec::new();
    let mut samples = Vec::new();
    for observed in observed {
        assert_eq!(observed.endpoint_id, Uuid::from_u128(0xe1));
        assert_eq!(observed.generation, 3);
        match &observed.item {
            Item::Poll(poll) => polls.push(poll.clone()),
            Item::Sample(sample) => samples.push(sample.clone()),
        }
    }
    (polls, samples)
}

/// What `/master.m3u8` of a [`LadderHttp`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MasterAnswer {
    /// 404, as before a stream starts.
    NotFound,
    /// The media playlist of the first rendition, as a packager building its ladder or a
    /// failover origin may serve at the ladder's URL.
    Media,
    /// The multivariant playlist.
    Ladder,
}

/// A ladder of `renditions` variants (`r0/index.m3u8`, ...) at `/master.m3u8`, behind the
/// session's HTTP port, whose media playlists never change unless [`LadderHttp::live`]. Every
/// playlist answer takes `delay`; the most playlist fetches in flight at once is kept, and
/// each path served.
pub(crate) struct LadderHttp {
    clock: PausedClock,
    renditions: usize,
    delay: Duration,
    live: bool,
    segment_delay: Duration,
    unresolvable: Option<usize>,
    /// Renditions below this index answer 404.
    failing: usize,
    /// What `/master.m3u8` answers from each second of the test on, in order.
    master: Vec<(u64, MasterAnswer)>,
    /// Every media playlist answers 404 from this second of the test on.
    media_fails_from: Option<u64>,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    served: Mutex<Vec<String>>,
}

impl LadderHttp {
    pub(crate) fn new(clock: &PausedClock, renditions: usize, delay: Duration) -> Self {
        Self {
            clock: clock.clone(),
            renditions,
            delay,
            live: false,
            segment_delay: Duration::ZERO,
            unresolvable: None,
            failing: 0,
            master: vec![(0, MasterAnswer::Ladder)],
            media_fails_from: None,
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            served: Mutex::new(Vec::new()),
        }
    }

    /// The first `count` renditions the ladder lists answer 404, as when their encoder outputs
    /// or origin paths fail.
    pub(crate) fn failing(mut self, count: usize) -> Self {
        self.failing = count;
        self
    }

    /// The ladder lists rendition `index` at a URI that does not resolve (an IPv6 host left
    /// open), `http://[::1/r<index>/index.m3u8`, keyed `r<index>/index.m3u8`.
    pub(crate) fn unresolvable(mut self, index: usize) -> Self {
        self.unresolvable = Some(index);
        self
    }

    /// `/master.m3u8` answers each of `answers` from its second of the test on (the ladder
    /// before the first).
    pub(crate) fn master(mut self, answers: &[(u64, MasterAnswer)]) -> Self {
        self.master.extend_from_slice(answers);
        self
    }

    /// Every media playlist answers 404 from second `from` of the test on, as when the
    /// packager stops.
    pub(crate) fn media_fails_from(mut self, from: u64) -> Self {
        self.media_fails_from = Some(from);
        self
    }

    /// Media playlists that gain a 4 s segment every 4 s of the test, keeping the newest 3.
    pub(crate) fn live(mut self) -> Self {
        self.live = true;
        self
    }

    /// Every segment download takes `delay`.
    pub(crate) fn segment_delay(mut self, delay: Duration) -> Self {
        self.segment_delay = delay;
        self
    }

    /// The most playlist fetches that were in flight at once.
    pub(crate) fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    pub(crate) fn served(&self) -> Vec<String> {
        self.served.lock().unwrap().clone()
    }

    fn body(&self, path: &str) -> Option<String> {
        if path == "/master.m3u8" {
            let now = self.clock.elapsed().as_secs();
            let answer = self
                .master
                .iter()
                .rev()
                .find(|(from, _)| *from <= now)
                .map_or(MasterAnswer::Ladder, |(_, answer)| *answer);
            match answer {
                MasterAnswer::NotFound => return None,
                MasterAnswer::Media => return self.media(0),
                MasterAnswer::Ladder => {}
            }
            let mut body = String::from("#EXTM3U\n");
            for index in 0..self.renditions {
                let host = if self.unresolvable == Some(index) {
                    "http://[::1/"
                } else {
                    ""
                };
                body.push_str(&format!(
                    "#EXT-X-STREAM-INF:BANDWIDTH={}\n{host}r{index}/index.m3u8\n",
                    100_000 * (index + 1)
                ));
            }
            return Some(body);
        }
        let index: usize = path
            .strip_prefix("/r")?
            .strip_suffix("/index.m3u8")?
            .parse()
            .ok()?;
        self.media(index)
    }

    /// The media playlist of rendition `index`, `None` when it fails or is not listed.
    fn media(&self, index: usize) -> Option<String> {
        if self
            .media_fails_from
            .is_some_and(|from| self.clock.elapsed().as_secs() >= from)
        {
            return None;
        }
        let newest = if self.live {
            3 + self.clock.elapsed().as_secs() / 4
        } else {
            3
        };
        (index < self.renditions && index >= self.failing).then(|| {
            let mut body = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:{}\n",
                newest - 2
            );
            for sequence in newest - 2..=newest {
                body.push_str(&format!("#EXTINF:4.0,\n{sequence}.ts\n"));
            }
            body
        })
    }
}

#[async_trait]
impl Http for LadderHttp {
    async fn fetch(&self, request: &FetchRequest) -> Fetch {
        let started_at = self.clock.now();
        let url = request.url();
        self.served.lock().unwrap().push(url.path().to_owned());
        let playlist = request.kind() == RequestKind::Playlist;
        if playlist {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        } else {
            tokio::time::sleep(self.segment_delay).await;
        }
        let body = if playlist {
            self.body(url.path())
        } else {
            Some(String::new())
        };
        let status: u16 = if body.is_some() { 200 } else { 404 };
        let record = FetchRecord {
            started_at,
            kind: request.kind(),
            url: Redaction::new().url(url),
            redirects: Vec::new(),
            elapsed: SignedDuration::try_from(self.delay).unwrap(),
            response: Some(ResponseRecord {
                status,
                server_ip: None,
                headers: Vec::new(),
                time_to_first_byte: SignedDuration::ZERO,
                bytes: body
                    .as_ref()
                    .map_or(0, |body| u64::try_from(body.len()).unwrap()),
            }),
        };
        let outcome = match body {
            Some(body) => Ok(Bytes::from(body)),
            None => Err(FetchFailure::new(FailureKind::HttpStatus(404), "")),
        };
        Fetch::new(record, outcome, url.clone())
    }

    fn limits(&self) -> Limits {
        Limits::default()
    }
}
