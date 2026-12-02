#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]
//! The probe rules against the fake origin over HTTP, through the real hardened fetcher (plan
//! task 1.2.5).
//!
//! A probe reads the origin the way an agent does (the ladder every target duration, each
//! rendition at the reload cadence of RFC 8216 section 6.3.4, the newest segment of every
//! rendition whenever one appears), but every request leaves through the fetcher: its address
//! policy, its limits and its records, over a real loopback socket to the origin's media port.
//! What comes back goes through the real HLS reader of `stonefly-infra-media` into the real
//! `EndpointState` of `stonefly-domain`. testkit's `origin_rules` is the network-free
//! precursor; these tests answer whether anything between the socket and the rules changes a
//! verdict.
//!
//! Stream time is a `FixedClock` shared by the origin and the fetcher (its `Clock` port), so the
//! records carry stream time and minutes of it take a second or two of wall time. The probe
//! moves it in fixed ticks and never while a request is in flight, so what each read lists is
//! the same on every run. Durations are the one thing still measured on the wall clock: the
//! fetcher times requests on a monotonic clock whatever its `Clock` says, which is what lets
//! a throttled body reach `segment_slow` with its real timing. Its own timeouts stay real and
//! short.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use stonefly_application::ports::Clock;
use stonefly_domain::probe::{
    CheckKind, CheckResult, CheckSet, EndpointState, FailureKind, FetchFailure, Judging,
    LadderOutcome, LadderRead, Level, Observations, ReadOutcome, RenditionKey, RenditionRead,
    SampleOutcome, SegmentSample, Status, Thresholds,
};
use stonefly_infra_http::{
    AddressPolicy, CredentialScheme, CredentialSpec, Fetch, FetchRecord, FetchRequest, Fetcher,
    Limits, RequestKind, StaticCredentials,
};
use stonefly_infra_media::hls::{self, Playlist};
use stonefly_infra_media::{Manifest, ManifestFormat, reader_for};
use stonefly_testkit::FixedClock;
use stonefly_testkit::origin::{
    Fault, Name, Origin, OriginConfig, RenditionConfig, RunningOrigin, SlowMode, StreamConfig,
    SyntheticSegments, Target, Token,
};
use url::Url;

const STREAM: &str = "demo";
/// How far the probe moves stream time between looks at its schedule.
const TICK: SignedDuration = SignedDuration::from_millis(250);
/// The budget of one playlist request. Short, like every limit here: the origin is local.
const PLAYLIST_TOTAL: Duration = Duration::from_secs(3);
/// Where the origin listens, and so the one address the fetch policy lets through.
const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
/// Synthetic, and only ever shown to the origin.
const TOKEN: &str = "synthetic-bearer-t0ken-5f3a";

fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

fn millis(n: i64) -> SignedDuration {
    SignedDuration::from_millis(n)
}

/// 0.3 s past a segment boundary of every stream here, so no read lands on the instant a
/// segment completes and nothing depends on which side of that instant it falls.
fn default_start() -> Timestamp {
    "2026-06-01T00:00:00.3Z".parse().unwrap()
}

/// One stream, `demo`, on the origin's default epoch, with renditions given as name and
/// bandwidth. Low bandwidths keep the long runs cheap: segment bytes are synthetic.
fn stream(segment: SignedDuration, window: u32, renditions: &[(&str, u64)]) -> OriginConfig {
    let renditions = renditions
        .iter()
        .map(|(name, bandwidth)| RenditionConfig {
            name: Name::parse(name).unwrap(),
            bandwidth: *bandwidth,
            resolution: None,
            codecs: "avc1.64001f,mp4a.40.2".to_owned(),
        })
        .collect();
    OriginConfig {
        streams: vec![StreamConfig {
            name: Name::parse(STREAM).unwrap(),
            renditions,
            segment_duration: segment,
            window,
            epoch: "2026-01-01T00:00:00Z".parse().unwrap(),
        }],
    }
}

/// The fetcher's limits, short so a broken request fails within a second or two of wall time.
fn limits() -> Limits {
    Limits {
        dns: Duration::from_secs(1),
        connect: Duration::from_secs(1),
        first_byte: Duration::from_secs(2),
        max_total: Duration::from_secs(5),
        ..Limits::default()
    }
}

fn bearer(token: &str) -> Arc<dyn CredentialScheme> {
    let credentials = StaticCredentials::new()
        .bearer(SecretString::from(token))
        .unwrap();
    CredentialSpec::Static(credentials).into_scheme()
}

/// Which edge serves each playlist read when the stream has several.
#[derive(Debug, Clone, Copy)]
enum Spread {
    /// One turn for every playlist read in order, ladder and renditions alike, as DNS round
    /// robin hands out addresses to whatever connects next.
    RoundRobin,
    /// Each playlist's own reads alternate between the edges: two reads in a row of one
    /// rendition never come from the same copy.
    Alternate,
    /// Each read picks an edge from a xorshift sequence with this seed, so runs of reads
    /// from one copy, then from the other, come in every length.
    Shuffled(u64),
}

struct Setup {
    config: OriginConfig,
    edges: usize,
    spread: Spread,
    /// Whether each reload waits up to three ticks past its RFC 8216 time, as an agent's
    /// scheduling does. Without it the reloads keep one phase against the caches' refills.
    jitter: bool,
    credentials: Option<Arc<dyn CredentialScheme>>,
}

impl Setup {
    fn new(config: OriginConfig) -> Self {
        Self {
            config,
            edges: 1,
            spread: Spread::RoundRobin,
            jitter: false,
            credentials: None,
        }
    }

    fn builtin() -> Self {
        Self::new(OriginConfig::builtin().unwrap())
    }
}

/// One origin on its own loopback port. The origin handle injects its faults directly: the
/// control API's handler makes the same call, and the stream time it stamps them with is the
/// probe's.
struct Edge {
    origin: Origin,
    server: RunningOrigin,
}

struct RenditionProbe {
    key: RenditionKey,
    path: String,
    next_reload: Timestamp,
    newest: Option<u64>,
    sampled: Option<u64>,
}

/// When a check first reached a level, in stream time (the start of the read that took it
/// there), and for how long the rendition its verdict names had then listed the same newest
/// segment, from the read that first listed it to the latest successful read (the span
/// `playlist_stalled` judges).
#[derive(Debug, Clone, Copy)]
struct Reached {
    at: Timestamp,
    unchanged_for: Option<SignedDuration>,
}

struct Probe {
    fetcher: Fetcher,
    clock: Arc<FixedClock>,
    edges: Vec<Edge>,
    spread: Spread,
    /// Reads taken so far per playlist path, or all together under "" for round robin.
    turns: BTreeMap<String, usize>,
    jitter: bool,
    /// The xorshift state behind a shuffled spread and the jitter.
    random: u64,
    credentials: Option<Arc<dyn CredentialScheme>>,
    target: SignedDuration,
    renditions: Vec<RenditionProbe>,
    next_ladder: Timestamp,
    state: EndpointState,
    checks: CheckSet,
    thresholds: Thresholds,
    /// Every fetch's record, in order.
    records: Vec<FetchRecord>,
    /// Every segment sample, in order.
    samples: Vec<SegmentSample>,
    /// The worst result each check reached since the last `forget`.
    worst: BTreeMap<CheckKind, CheckResult>,
    /// When each check first reached each level since the last `forget`.
    reached: BTreeMap<(CheckKind, &'static str), Reached>,
    /// The first time the endpoint went down, with the reason, since the last `forget`.
    down: Option<(Timestamp, String)>,
    /// Successful reads that listed an older newest segment than the read of the same
    /// playlist before them.
    steps_back: usize,
    /// Each warning `production_rate` gave since the last `forget`, as it was first given.
    rate_warnings: Vec<String>,
}

impl Probe {
    async fn start(setup: Setup) -> Self {
        let start = default_start();
        let clock = Arc::new(FixedClock::at(start));
        let mut edges = Vec::new();
        for _ in 0..setup.edges {
            let origin = Origin::new(
                setup.config.clone(),
                clock.clone(),
                Arc::new(SyntheticSegments),
            )
            .unwrap();
            let server = RunningOrigin::start(origin.clone()).await.unwrap();
            edges.push(Edge { origin, server });
        }
        // The origin's loopback address stands in for the public internet, as in kind and CI;
        // every other internal address stays refused.
        let policy = AddressPolicy::new().allow(["127.0.0.1/32".parse::<IpNet>().unwrap()]);
        let fetcher = Fetcher::builder(policy)
            .clock(clock.clone())
            .limits(limits())
            .build()
            .unwrap();
        let config = &setup.config.streams[0];
        let target = config.timeline().unwrap().target_duration();
        let renditions = config
            .renditions
            .iter()
            .map(|rendition| RenditionProbe {
                key: RenditionKey::parse(&format!("{}/index.m3u8", rendition.name)).unwrap(),
                path: format!("/live/{STREAM}/{}/index.m3u8", rendition.name),
                next_reload: start,
                newest: None,
                sampled: None,
            })
            .collect();
        Self {
            fetcher,
            clock,
            edges,
            spread: setup.spread,
            turns: BTreeMap::new(),
            jitter: setup.jitter,
            random: match setup.spread {
                // Xorshift never leaves zero.
                Spread::Shuffled(seed) => seed.max(1),
                Spread::RoundRobin | Spread::Alternate => 0x2545_f491_4f6c_dd1d,
            },
            credentials: setup.credentials,
            target: secs(i64::try_from(target).unwrap()),
            renditions,
            next_ladder: start,
            state: EndpointState::new(),
            checks: CheckSet::transport(),
            thresholds: Thresholds::default(),
            records: Vec::new(),
            samples: Vec::new(),
            worst: BTreeMap::new(),
            reached: BTreeMap::new(),
            down: None,
            steps_back: 0,
            rate_warnings: Vec::new(),
        }
    }

    fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Applies `fault` on every edge.
    fn fault(&self, fault: &Fault) {
        for edge in 0..self.edges.len() {
            self.fault_on(edge, fault);
        }
    }

    fn fault_on(&self, edge: usize, fault: &Fault) {
        self.edges[edge]
            .origin
            .apply_fault(STREAM, fault.clone())
            .unwrap();
    }

    fn clear(&self) {
        for edge in &self.edges {
            edge.origin.clear_faults(STREAM).unwrap();
        }
    }

    fn forget(&mut self) {
        self.worst.clear();
        self.reached.clear();
        self.down = None;
        self.rate_warnings.clear();
    }

    fn result(&self, kind: CheckKind) -> &CheckResult {
        self.state.result(kind).unwrap()
    }

    fn level(&self, kind: CheckKind) -> Level {
        self.result(kind).verdict.level
    }

    /// The worst level `kind` reached since the last `forget`.
    fn worst(&self, kind: CheckKind) -> Level {
        self.worst
            .get(&kind)
            .map_or(Level::Unknown, |result| result.verdict.level)
    }

    fn reached(&self, kind: CheckKind, level: Level) -> Option<Reached> {
        self.reached.get(&(kind, level.as_str())).copied()
    }

    /// Every check's worst level since the last `forget`, for failure messages.
    fn worst_levels(&self) -> String {
        self.worst
            .values()
            .map(|result| format!("{}: {:?}", result.kind, result.verdict))
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn run(&mut self, duration: SignedDuration) {
        let end = self.now().checked_add(duration).unwrap();
        while self.now() < end {
            self.tick().await;
            self.clock.advance(TICK);
        }
    }

    async fn tick(&mut self) {
        let now = self.now();
        if now >= self.next_ladder {
            let wait = self.target + self.jitter();
            self.next_ladder = now.checked_add(wait).unwrap();
            self.read_ladder().await;
        }
        for index in 0..self.renditions.len() {
            if now >= self.renditions[index].next_reload {
                self.read_rendition(index).await;
            }
        }
    }

    /// The edge the next read of `path` goes to.
    fn pick(&mut self, path: &str) -> usize {
        let key = match self.spread {
            Spread::RoundRobin => String::new(),
            Spread::Alternate => path.to_owned(),
            Spread::Shuffled(_) => {
                let edges = u64::try_from(self.edges.len()).unwrap();
                return usize::try_from(self.random() % edges).unwrap();
            }
        };
        let turn = self.turns.entry(key).or_insert(0);
        let edge = *turn % self.edges.len();
        *turn += 1;
        edge
    }

    fn random(&mut self) -> u64 {
        let mut x = self.random;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.random = x;
        x
    }

    /// How long past its RFC 8216 time the next reload waits.
    fn jitter(&mut self) -> SignedDuration {
        if !self.jitter {
            return SignedDuration::ZERO;
        }
        TICK * i32::try_from(self.random() % 4).unwrap()
    }

    /// The oldest copy of a media playlist `edge` served: the largest `Age` the fetcher
    /// recorded from it, in whole seconds.
    fn oldest_copy(&self, edge: usize) -> u64 {
        let base = self.edges[edge].server.media_url("/");
        self.records
            .iter()
            .filter(|record| record.url.as_str().starts_with(&base))
            .flat_map(|record| record.response.iter().flat_map(|r| r.headers.iter()))
            .filter(|header| header.name == "age")
            .map(|header| header.value.parse::<u64>().unwrap())
            .max()
            .unwrap_or(0)
    }

    fn url(&self, edge: usize, path: &str) -> Url {
        Url::parse(&self.edges[edge].server.media_url(path)).unwrap()
    }

    async fn fetch(&mut self, url: Url, kind: RequestKind, total: Duration) -> Fetch {
        let mut request = FetchRequest::new(url, kind, total).unwrap();
        if let Some(credentials) = &self.credentials {
            request = request.credentials(Arc::clone(credentials));
        }
        let fetch = self.fetcher.fetch(&request).await;
        self.records.push(fetch.record.clone());
        fetch
    }

    async fn read_ladder(&mut self) {
        let path = format!("/live/{STREAM}/master.m3u8");
        let edge = self.pick(&path);
        let url = self.url(edge, &path);
        let fetch = self.fetch(url, RequestKind::Playlist, PLAYLIST_TOTAL).await;
        let outcome = match fetch.outcome {
            Err(failure) => LadderOutcome::Failed(failure),
            Ok(body) => match reader_for(ManifestFormat::Hls).read(&body) {
                Ok(Manifest::Ladder(snapshot)) => LadderOutcome::Ok(snapshot),
                Ok(Manifest::Rendition(_)) => LadderOutcome::Failed(FetchFailure::new(
                    FailureKind::Invalid,
                    "a media playlist where the ladder was expected",
                )),
                Err(unreadable) => LadderOutcome::Failed(unreadable.into()),
            },
        };
        self.observe(Observations {
            ladder_reads: vec![LadderRead {
                started_at: fetch.record.started_at,
                outcome,
            }],
            ..Observations::default()
        });
    }

    async fn read_rendition(&mut self, index: usize) {
        let path = self.renditions[index].path.clone();
        let edge = self.pick(&path);
        let url = self.url(edge, &path);
        let fetch = self
            .fetch(url.clone(), RequestKind::Playlist, PLAYLIST_TOTAL)
            .await;
        // Both from the fetcher's record: the start in stream time, the length on the wall.
        let started_at = fetch.record.started_at;
        let elapsed = fetch.record.elapsed;
        let mut sample = None;
        let outcome = match fetch.outcome {
            Err(failure) => ReadOutcome::Failed(failure),
            Ok(body) => match reader_for(ManifestFormat::Hls).read(&body) {
                Ok(Manifest::Rendition(snapshot)) => {
                    sample = self.newest_playable(index, &body);
                    ReadOutcome::Ok(snapshot)
                }
                Ok(Manifest::Ladder(_)) => ReadOutcome::Failed(FetchFailure::new(
                    FailureKind::Invalid,
                    "a ladder where a media playlist was expected",
                )),
                Err(unreadable) => ReadOutcome::Failed(unreadable.into()),
            },
        };
        // RFC 8216 section 6.3.4: reload after a target duration when the playlist changed,
        // after half of one when it did not (or the read failed).
        let (changed, target) = match &outcome {
            ReadOutcome::Ok(snapshot) => {
                let previous = self.renditions[index]
                    .newest
                    .replace(snapshot.newest_sequence);
                if previous.is_some_and(|previous| snapshot.newest_sequence < previous) {
                    self.steps_back += 1;
                }
                (
                    previous != Some(snapshot.newest_sequence),
                    snapshot.target_duration,
                )
            }
            ReadOutcome::Failed(_) => (false, self.target),
        };
        let wait = (if changed { target } else { target / 2 }) + self.jitter();
        self.renditions[index].next_reload = started_at.checked_add(wait).unwrap();
        let key = self.renditions[index].key.clone();
        self.observe(Observations {
            rendition_reads: vec![RenditionRead {
                rendition: key.clone(),
                started_at,
                elapsed,
                outcome,
            }],
            ..Observations::default()
        });

        // Time every new segment, as the full profile does, from the edge that listed it,
        // with the budget the fetcher gives a stream of its segment duration.
        if let Some((sequence, uri, duration)) = sample {
            let budget = self
                .fetcher
                .limits()
                .total_budget(Duration::try_from(duration).unwrap());
            let fetch = self
                .fetch(url.join(&uri).unwrap(), RequestKind::Segment, budget)
                .await;
            let outcome = match (&fetch.outcome, &fetch.record.response) {
                (Ok(_), Some(response)) => SampleOutcome::Downloaded {
                    time_to_first_byte: response.time_to_first_byte,
                    total: fetch.record.elapsed,
                    bytes: response.bytes,
                },
                (Ok(_), None) => panic!("a segment fetched without a response: {fetch:?}"),
                (Err(failure), _) => SampleOutcome::Failed(failure.clone()),
            };
            let sample = SegmentSample {
                rendition: key,
                sequence,
                started_at: fetch.record.started_at,
                segment_duration: duration,
                outcome,
            };
            self.samples.push(sample.clone());
            self.observe(Observations {
                segment_samples: vec![sample],
                ..Observations::default()
            });
        }
    }

    /// The newest segment a player would play (gaps are skipped) when it is new to this
    /// probe: its sequence number, URI and declared duration.
    fn newest_playable(
        &mut self,
        index: usize,
        body: &[u8],
    ) -> Option<(u64, String, SignedDuration)> {
        let Ok(parsed) = hls::parse(body) else {
            return None;
        };
        let Playlist::Media(media) = parsed.playlist else {
            return None;
        };
        let (position, segment) = media
            .segments
            .iter()
            .enumerate()
            .rev()
            .find(|(_, segment)| !segment.gap)?;
        let sequence = media.sequence_of(position);
        let rendition = &mut self.renditions[index];
        if rendition.sampled.is_some_and(|sampled| sampled >= sequence) {
            return None;
        }
        rendition.sampled = Some(sequence);
        let duration = SignedDuration::try_from_secs_f64(segment.duration).unwrap();
        Some((sequence, segment.uri.clone(), duration))
    }

    fn observe(&mut self, mut observations: Observations) {
        // The agent's clock is the origin's: the offset is measured as zero.
        observations.clock_offset = Some(SignedDuration::ZERO);
        // Stream time stands still while a request is in flight, so this is when the read or
        // sample that brought these observations started.
        let at = self.now();
        let changes = self
            .state
            .apply(&observations, &Judging::new(&self.checks, &self.thresholds));
        if self.down.is_none()
            && let Some(change) = changes.iter().find(|change| change.to == Status::Down)
        {
            self.down = Some((change.at, change.reason.clone()));
        }
        let results: Vec<CheckResult> = self.state.results().cloned().collect();
        for result in results {
            let level = result.verdict.level;
            if result.kind == CheckKind::ProductionRate
                && level == Level::Warn
                && self.rate_warnings.last() != Some(&result.verdict.summary)
            {
                self.rate_warnings.push(result.verdict.summary.clone());
            }
            if !self.reached.contains_key(&(result.kind, level.as_str())) {
                let unchanged_for = self.unchanged_for(result.verdict.rendition.as_ref());
                self.reached
                    .insert((result.kind, level.as_str()), Reached { at, unchanged_for });
            }
            let worse = self
                .worst
                .get(&result.kind)
                .is_none_or(|worst| level.severity() > worst.verdict.level.severity());
            if worse {
                self.worst.insert(result.kind, result);
            }
        }
    }

    fn unchanged_for(&self, key: Option<&RenditionKey>) -> Option<SignedDuration> {
        let rendition = self.state.history().rendition(key?)?;
        Some(
            rendition
                .last_ok_at()?
                .duration_since(rendition.newest_first_seen_at()?),
        )
    }
}

fn in_target_durations(duration: SignedDuration, target: SignedDuration) -> f64 {
    duration.as_secs_f64() / target.as_secs_f64()
}

// --- a healthy stream ----------------------------------------------------------------------

#[tokio::test]
async fn a_healthy_stream_read_for_30_s_through_the_fetcher_passes_every_check() {
    let mut probe = Probe::start(Setup::builtin()).await;
    let started = probe.now();
    probe.run(secs(30)).await;
    for kind in CheckKind::ALL {
        assert_eq!(
            probe.level(kind),
            Level::Ok,
            "{kind}: {:?}",
            probe.result(kind)
        );
        assert!(
            probe.worst(kind).severity() <= Level::Ok.severity(),
            "{kind}: {:?}",
            probe.worst.get(&kind)
        );
    }
    assert_eq!(probe.state.status(), Status::Up);

    // Every request crossed the socket to the origin and succeeded, and the fetcher stamped
    // each with stream time from the clock it was given, not with the wall clock.
    let kinds = |kind| probe.records.iter().filter(|r| r.kind == kind).count();
    assert!(
        kinds(RequestKind::Playlist) > 30 && kinds(RequestKind::Segment) > 15,
        "{} records",
        probe.records.len()
    );
    for record in &probe.records {
        let response = record.response.as_ref().unwrap();
        assert_eq!(response.status, 200, "{record:?}");
        assert_eq!(response.server_ip, Some(LOOPBACK), "{record:?}");
        assert!(
            (started..probe.now()).contains(&record.started_at),
            "{record:?}"
        );
    }
    // Segment bodies were read to the end and counted, then dropped.
    for sample in &probe.samples {
        let SampleOutcome::Downloaded { bytes, .. } = sample.outcome else {
            panic!("{sample:?}");
        };
        assert!(bytes > 100_000, "{sample:?}");
    }
}

// --- playlist_stalled ----------------------------------------------------------------------

#[tokio::test]
async fn a_stall_fails_playlist_stalled_once_the_playlist_stood_still_past_4_target_durations() {
    let mut probe = Probe::start(Setup::builtin()).await;
    probe.run(secs(40)).await;
    assert_eq!(probe.level(CheckKind::PlaylistStalled), Level::Ok);
    probe.forget();

    let applied = probe.now();
    probe.fault(&Fault::Stall { rendition: None });
    probe.run(secs(30)).await;
    let stalled = CheckKind::PlaylistStalled;
    assert_eq!(probe.state.status(), Status::Down);
    // The stall's own result and timing, not the endpoint's reason, which names whichever
    // failing check comes first: the live edge could fail first under another rule.
    let result = probe.result(stalled);
    assert_eq!(result.verdict.level, Level::Fail, "{result:?}");
    assert!(
        result.verdict.summary.contains("no new segment"),
        "{result:?}"
    );
    // Nothing new arrives, so the live edge cannot say segments flow, nor that this is not a
    // stall: neither its latest nor its worst verdict may.
    for edge in [
        probe.result(CheckKind::LiveEdge),
        &probe.worst[&CheckKind::LiveEdge],
    ] {
        for claim in ["not a stall", "segments flow"] {
            assert!(!edge.verdict.summary.contains(claim), "{edge:?}");
        }
    }

    // Each level lands on the first read past its factor. A playlist that stands still is
    // reloaded every half target duration, so that read comes at most half of one later.
    let target = probe.target;
    let warned = probe.reached(stalled, Level::Warn).unwrap();
    let failed = probe.reached(stalled, Level::Fail).unwrap();
    let warned_after = in_target_durations(warned.unchanged_for.unwrap(), target);
    let failed_after = in_target_durations(failed.unchanged_for.unwrap(), target);
    assert!(
        warned_after > 2.5 && warned_after <= 3.0,
        "warned after {warned_after} target durations"
    );
    assert!(
        failed_after > 4.0 && failed_after <= 4.5,
        "failed after {failed_after} target durations"
    );
    // The newest segment was first listed at most a target duration before the stall.
    let since_applied = in_target_durations(failed.at.duration_since(applied), target);
    assert!(
        (3.0..=4.5).contains(&since_applied),
        "failed {since_applied} target durations after the stall"
    );

    let cleared = probe.now();
    probe.clear();
    probe.run(secs(10)).await;
    let ok = probe.reached(stalled, Level::Ok).unwrap();
    let ok_after = in_target_durations(ok.at.duration_since(cleared), target);
    assert!(
        ok_after <= 2.0,
        "ok {ok_after} target durations after the clear"
    );
    assert_eq!(probe.level(stalled), Level::Ok);
}

// --- manifest_unreachable and rendition_missing ----------------------------------------------

#[tokio::test]
async fn a_404_on_every_media_playlist_warns_then_fails_manifest_unreachable() {
    let mut probe = Probe::start(Setup::builtin()).await;
    probe.run(secs(30)).await;
    probe.forget();

    let applied = probe.now();
    probe.fault(&Fault::HttpStatus {
        target: Target::Media,
        status: 404,
        rendition: None,
    });
    probe.run(secs(30)).await;
    let unreachable = CheckKind::ManifestUnreachable;
    let result = probe.result(unreachable);
    assert_eq!(result.verdict.level, Level::Fail, "{result:?}");
    assert!(result.verdict.summary.contains("HTTP 404"), "{result:?}");

    // ADR 0012: a warning after two failed reads in a row of every rendition, a failure once
    // the failures span more than 15 s. Each rendition fails first at its next reload, within
    // a target duration, and is then reloaded every half target duration.
    let target = probe.target.as_secs_f64();
    let after = |reached: Reached| reached.at.duration_since(applied).as_secs_f64();
    let warned = after(probe.reached(unreachable, Level::Warn).unwrap());
    let failed = after(probe.reached(unreachable, Level::Fail).unwrap());
    assert!(warned <= 1.5 * target, "warned {warned} s after");
    assert!(
        failed > 15.0 && failed <= 15.0 + 1.5 * target,
        "failed {failed} s after"
    );

    // The record of a failed read keeps the status and the address that answered it.
    let refused = probe
        .records
        .iter()
        .find(|record| record.started_at >= applied && record.url.as_str().contains("index"))
        .unwrap();
    let response = refused.response.as_ref().unwrap();
    assert_eq!(
        (response.status, response.server_ip),
        (404, Some(LOOPBACK)),
        "{refused:?}"
    );

    probe.clear();
    probe.run(probe.target).await;
    assert_eq!(probe.level(unreachable), Level::Ok);
}

#[tokio::test]
async fn a_404_on_one_media_playlist_warns_rendition_missing_and_leaves_the_stream_reachable() {
    let mut probe = Probe::start(Setup::builtin()).await;
    probe.run(secs(30)).await;
    probe.forget();

    probe.fault(&Fault::HttpStatus {
        target: Target::Media,
        status: 404,
        rendition: Some(Name::parse("720p").unwrap()),
    });
    probe.run(secs(30)).await;
    let missing = probe.result(CheckKind::RenditionMissing);
    assert_eq!(missing.verdict.level, Level::Warn, "{missing:?}");
    assert_eq!(
        missing.verdict.rendition.as_ref().map(RenditionKey::as_str),
        Some("720p/index.m3u8")
    );
    assert!(missing.verdict.summary.contains("HTTP 404"), "{missing:?}");
    // The other renditions still play, so the stream is degraded, never down.
    assert!(
        probe.worst(CheckKind::ManifestUnreachable).severity() <= Level::Ok.severity(),
        "{}",
        probe.worst_levels()
    );
    assert_eq!(probe.down, None);
}

// --- segment_slow --------------------------------------------------------------------------

#[tokio::test]
async fn a_throttled_segment_body_fails_segment_slow_through_its_real_download_time() {
    // Half-second segments, so a download slower than real time costs little wall time. The
    // origin sends the headers and a first piece at once and trickles the rest over the
    // delay: a slow body, not a slow first byte.
    let segment = millis(500);
    let delay = millis(650);
    let config = stream(segment, 8, &[("hi", 2_000_000), ("lo", 400_000)]);
    let mut probe = Probe::start(Setup::new(config)).await;
    probe.run(secs(5)).await;
    assert_eq!(probe.level(CheckKind::SegmentSlow), Level::Ok);
    probe.forget();

    let throttled_from = probe.samples.len();
    probe.fault(&Fault::SlowSegments {
        delay,
        mode: SlowMode::Throttle,
        rendition: Some(Name::parse("hi").unwrap()),
    });
    // Two samples in a row at or above real time fail the check; the throttled rendition is
    // sampled about once a second of stream time.
    probe.run(millis(2_500)).await;
    let result = probe.result(CheckKind::SegmentSlow);
    assert_eq!(result.verdict.level, Level::Fail, "{result:?}");
    assert_eq!(
        result.verdict.rendition.as_ref().map(RenditionKey::as_str),
        Some("hi/index.m3u8")
    );

    // The verdict rests on the fetcher's wall-clock timing of the body: the first byte came
    // at once and the body took at least the delay, a speed ratio of 1.3 or more.
    let throttled: Vec<&SegmentSample> = probe.samples[throttled_from..]
        .iter()
        .filter(|sample| sample.rendition.as_str() == "hi/index.m3u8")
        .collect();
    assert!(throttled.len() >= 2, "{throttled:?}");
    for sample in throttled {
        let SampleOutcome::Downloaded {
            time_to_first_byte,
            total,
            bytes,
        } = sample.outcome
        else {
            panic!("{sample:?}");
        };
        assert!(time_to_first_byte < delay && total >= delay, "{sample:?}");
        // 2 Mbit/s for half a second, give or take the last transport stream packet.
        assert!((124_000..=126_000).contains(&bytes), "{sample:?}");
        assert!(sample.speed_ratio().unwrap() >= 1.3, "{sample:?}");
    }
}

// --- require_token -------------------------------------------------------------------------

#[tokio::test]
async fn a_stream_that_requires_a_token_is_ok_with_a_static_bearer_credential() {
    let mut setup = Setup::builtin();
    setup.credentials = Some(bearer(TOKEN));
    let mut probe = Probe::start(setup).await;
    probe.fault(&Fault::RequireToken {
        token: Token::new(TOKEN).unwrap(),
    });
    probe.run(secs(30)).await;
    for kind in CheckKind::ALL {
        assert_eq!(
            probe.level(kind),
            Level::Ok,
            "{kind}: {:?}",
            probe.result(kind)
        );
    }
    // Segments too: the credential goes with every request to the endpoint's origin.
    assert!(probe.samples.len() > 15, "{} samples", probe.samples.len());
    for record in &probe.records {
        assert_eq!(record.status(), Some(200), "{record:?}");
        assert!(!format!("{record:?}").contains(TOKEN), "{record:?}");
    }
}

#[tokio::test]
async fn without_the_token_every_read_fails_403_and_the_record_shows_who_refused_but_no_token() {
    let mut probe = Probe::start(Setup::builtin()).await;
    probe.fault(&Fault::RequireToken {
        token: Token::new(TOKEN).unwrap(),
    });
    probe.run(secs(30)).await;
    let result = probe.result(CheckKind::ManifestUnreachable);
    assert_eq!(result.verdict.level, Level::Fail, "{result:?}");
    assert!(result.verdict.summary.contains("HTTP 403"), "{result:?}");
    assert!(probe.samples.is_empty(), "{:?}", probe.samples);

    // A wrong token is refused the same way, and neither the record nor the failure repeats
    // it: the status and the server's address are what the NOC needs.
    let wrong = "synthetic-wrong-t0ken-9c1e";
    let url = probe.url(0, &format!("/live/{STREAM}/master.m3u8"));
    let request = FetchRequest::new(url, RequestKind::Playlist, PLAYLIST_TOTAL)
        .unwrap()
        .credentials(bearer(wrong));
    let fetch = probe.fetcher.fetch(&request).await;
    let failure = fetch.outcome.as_ref().unwrap_err();
    assert_eq!(failure.kind, FailureKind::HttpStatus(403), "{fetch:?}");
    let response = fetch.record.response.as_ref().unwrap();
    assert_eq!(
        (response.status, response.server_ip),
        (403, Some(LOOPBACK)),
        "{fetch:?}"
    );
    for shown in [format!("{fetch:?}"), failure.to_string()] {
        assert!(!shown.contains(wrong) && !shown.contains(TOKEN), "{shown}");
    }
    for record in &probe.records {
        assert_eq!(record.status(), Some(403), "{record:?}");
        assert_eq!(
            record.response.as_ref().unwrap().server_ip,
            Some(LOOPBACK),
            "{record:?}"
        );
    }
}

// --- two edges with inconsistent caches ----------------------------------------------------

/// A stream served by two CDN edges in turn, as DNS round robin hands them out, each edge
/// holding its own copy of the media playlists with its own refill period. Consecutive reads
/// can then see copies up to a TTL apart, beyond the one-cache staleness bound the live edge's
/// growth rule rests on (ADR 0012; noted in PR #8).
#[derive(Debug, Clone, Copy)]
struct TwoEdges {
    segment: SignedDuration,
    /// Each edge's cache TTL; zero for an edge that serves the origin's playlist uncached.
    ttls: [SignedDuration; 2],
    /// How far the program date times run behind the timeline from the first read on: the
    /// stream's latency, constant, so the stream is healthy throughout.
    latency: SignedDuration,
    spread: Spread,
    jitter: bool,
}

impl TwoEdges {
    async fn start(self) -> Probe {
        let config = stream(self.segment, 6, &[("720p", 200_000), ("360p", 60_000)]);
        let mut setup = Setup::new(config);
        setup.edges = 2;
        setup.spread = self.spread;
        setup.jitter = self.jitter;
        let probe = Probe::start(setup).await;
        for (edge, ttl) in self.ttls.into_iter().enumerate() {
            if ttl.is_positive() {
                probe.fault_on(edge, &Fault::StaleCache { ttl });
            }
            probe.fault_on(
                edge,
                &Fault::PdtSkew {
                    by: -self.latency,
                    // An unsignalled step: the edges' latency, not a clock change at the
                    // encoder, so no discontinuity is announced.
                    discontinuity: false,
                },
            );
        }
        probe
    }
}

/// The cases each two-edge test runs: strict alternation on the RFC 8216 schedule, then round
/// robin and shuffled edges with jittered reloads, which break any phase lock between the
/// reads and the refills.
const SPREADS: [(Spread, bool); 3] = [
    (Spread::Alternate, false),
    (Spread::RoundRobin, true),
    (Spread::Shuffled(7), true),
];

#[tokio::test]
async fn a_healthy_stream_behind_edges_with_ttls_of_1_and_2_target_durations_never_goes_down() {
    // 3.84 s segments under a 4 s target duration, so the refills drift against the segment
    // boundaries as a CDN's do; refills that fall on the boundaries hide the difference. A
    // 10 s latency puts the lag on both sides of the 3 segment durations above which growth
    // can fail the live edge.
    for (spread, jitter) in SPREADS {
        let case = TwoEdges {
            segment: millis(3_840),
            ttls: [secs(4), secs(8)],
            latency: secs(10),
            spread,
            jitter,
        };
        let mut probe = case.start().await;
        probe.run(SignedDuration::from_mins(5)).await;
        assert_eq!(probe.down, None, "{case:?}\n{}", probe.worst_levels());
        // Edge 1 served copies older than edge 0 ever holds, as its Age headers record.
        let oldest = [probe.oldest_copy(0), probe.oldest_copy(1)];
        assert!(oldest[0] < 4 && oldest[1] >= 4, "{case:?}: {oldest:?}");
    }
}

#[tokio::test]
async fn a_healthy_stream_behind_edges_whose_copies_step_back_never_goes_down() {
    // A 10 s TTL (2.5 target durations) next to a 4 s one: a read from the older copy can
    // list an older newest segment than the read before it.
    for (spread, jitter) in SPREADS {
        let case = TwoEdges {
            segment: secs(4),
            ttls: [secs(4), secs(10)],
            latency: secs(10),
            spread,
            jitter,
        };
        let mut probe = case.start().await;
        probe.run(SignedDuration::from_mins(5)).await;
        assert!(probe.steps_back > 0, "{case:?}: the copies never disagreed");
        assert_eq!(probe.down, None, "{case:?}\n{}", probe.worst_levels());
    }
}

/// Watches the stream behind two edges for 3 minutes, slows its encoder to 0.85 x real
/// time, and returns how long after that the live edge failed, if it did within 5 minutes.
async fn starve_behind(ttls: [SignedDuration; 2]) -> (Probe, Option<f64>) {
    let case = TwoEdges {
        segment: secs(4),
        ttls,
        latency: secs(6),
        spread: Spread::Alternate,
        jitter: false,
    };
    let mut probe = case.start().await;
    probe.run(SignedDuration::from_mins(3)).await;
    assert_eq!(probe.down, None, "{case:?}\n{}", probe.worst_levels());
    probe.forget();
    let slowed = probe.now();
    probe.fault(&Fault::Drift { rate: 0.85 });
    probe.run(SignedDuration::from_mins(5)).await;
    let failed = probe
        .reached(CheckKind::LiveEdge, Level::Fail)
        .map(|reached| reached.at.duration_since(slowed).as_secs_f64());
    (probe, failed)
}

#[tokio::test]
async fn a_starving_encoder_behind_edges_whose_copies_never_step_back_goes_down() {
    // The lag grows by 9 s a minute. Behind edges refilling every 1 and 2 target durations
    // the reads never list an older segment than the read before, and the growth rule calls
    // it within the minute or so it takes behind one cache.
    let (probe, failed) = starve_behind([secs(4), secs(8)]).await;
    assert_eq!(probe.steps_back, 0);
    let failed = failed.unwrap();
    assert!(
        failed <= 120.0,
        "live edge failed {failed} s after the encoder slowed"
    );
}

/// The counterexample the two-edge runs found: the same starve, behind edges refilling every 1
/// and 2.5 target durations, or behind an uncached edge and one refilling every 2.5. Read as a
/// sequence restart, each step back between the copies cleared the live edge's lag samples
/// and the production rate's progress, so the live edge kept "measuring" while the lag grew
/// past 60 s and the endpoint stayed degraded on `production_rate` ("went back ... encoder
/// restart or failover"); in a sweep the live edge had not failed after 15 minutes in 11 of
/// 24 runs with TTLs of 4 and 10 s, and in all 24 with 0 and 10 s. A copy that lists what
/// earlier reads already saw is now a stale copy, not a restart: it neither clears the
/// measurement nor feeds it. The live edge fails 92 s after the encoder slows behind TTLs of 4
/// and 10 s (40 steps back) and 108 s behind 0 and 10 s (52), against 38 s behind the edges
/// above that never step back: once copies step back, any edge may serve any read, so a new
/// segment's arrival is bounded by the oldest a copy may be (2.5 target durations) rather
/// than by the previous read.
#[tokio::test]
async fn a_starving_encoder_behind_edges_whose_copies_step_back_goes_down() {
    for ttls in [[secs(4), secs(10)], [SignedDuration::ZERO, secs(10)]] {
        let (probe, failed) = starve_behind(ttls).await;
        assert!(probe.steps_back > 0, "{ttls:?}: the copies never disagreed");
        assert!(
            failed.is_some_and(|failed| failed <= 120.0),
            "{ttls:?}: {failed:?}, {} steps back\n{:?}\n{}",
            probe.steps_back,
            probe.result(CheckKind::LiveEdge),
            probe.worst_levels()
        );
        assert!(
            probe
                .rate_warnings
                .iter()
                .all(|warning| !warning.contains("went back")),
            "{ttls:?}: {:?}",
            probe.rate_warnings
        );
    }
}

#[tokio::test]
async fn a_healthy_stream_behind_edges_whose_copies_step_back_never_reads_as_a_restart() {
    // Every step back here is a copy from the staler edge, listing segments the reads already
    // saw with the timestamps they had: never a sequence restart. So production_rate never
    // warns "went back", and no rendition's history records a restart.
    for ttls in [[secs(4), secs(10)], [SignedDuration::ZERO, secs(10)]] {
        for (spread, jitter) in SPREADS {
            let case = TwoEdges {
                segment: secs(4),
                ttls,
                latency: secs(10),
                spread,
                jitter,
            };
            let mut probe = case.start().await;
            probe.run(SignedDuration::from_mins(5)).await;
            assert!(probe.steps_back > 0, "{case:?}: the copies never disagreed");
            assert!(
                probe.rate_warnings.is_empty(),
                "{case:?}: {:?}",
                probe.rate_warnings
            );
            for (key, rendition) in probe.state.history().renditions() {
                assert_eq!(rendition.restart(), None, "{case:?}: {key}");
            }
            assert_eq!(probe.down, None, "{case:?}\n{}", probe.worst_levels());
        }
    }
}

// --- production_rate from the first read ----------------------------------------------------

/// One edge caching for 6 s (1.5 target durations) in front of 3.84 s segments, read from
/// the first request on: the first read's copy is as old as the cache made it, which no read
/// before it can bound.
async fn behind_one_cache_from_the_first_read() -> Probe {
    let config = stream(millis(3_840), 6, &[("720p", 200_000), ("360p", 60_000)]);
    let probe = Probe::start(Setup::new(config)).await;
    probe.fault(&Fault::StaleCache { ttl: secs(6) });
    probe
}

#[tokio::test]
async fn a_cache_older_than_the_first_read_is_not_slow_production() {
    // The cache refilled 0.3 s before the first read, just after a segment completed. The
    // reads 4, 6 and 10 s later listed one new segment (the refill at 6 s): from the first
    // read to the latest, 1 segment in 10 s where 2.6 were due, which warned "slower than
    // real time" on a healthy stream 10 to 12 s in. Counted between the reads that first
    // listed each segment, and judged on the shortest time they allow, it never warns.
    let mut probe = behind_one_cache_from_the_first_read().await;
    probe.run(SignedDuration::from_mins(2)).await;
    assert!(probe.rate_warnings.is_empty(), "{:?}", probe.rate_warnings);
    assert_eq!(probe.level(CheckKind::ProductionRate), Level::Ok);
    assert_eq!(probe.down, None, "{}", probe.worst_levels());
}

#[tokio::test]
async fn an_encoder_slow_from_the_first_read_still_warns_production_rate() {
    // The same stream produced at 0.3 x real time from the start: a segment every 12.8 s.
    let mut probe = behind_one_cache_from_the_first_read().await;
    let started = probe.now();
    probe.fault(&Fault::Drift { rate: 0.3 });
    probe.run(SignedDuration::from_mins(2)).await;
    let warned = probe
        .reached(CheckKind::ProductionRate, Level::Warn)
        .map(|reached| reached.at.duration_since(started).as_secs_f64());
    assert!(
        warned.is_some_and(|warned| warned <= 60.0),
        "{warned:?}: {:?}",
        probe.rate_warnings
    );
    assert!(
        probe.rate_warnings[0].contains("slower than real time"),
        "{:?}",
        probe.rate_warnings
    );
}
