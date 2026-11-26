//! The whole agent in process, on paused time: it registers with what its registries hold,
//! long polls, probes what it is assigned through the session port, uploads what it sees with
//! its clock offset, is ready while it polls, and stops in order, sending what it holds and
//! then deregistering, retrying a 5xx briefly within its shutdown grace.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod support;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use stonefly_agent_core::agent::{Agent, AgentParts, AgentSettings, DEREGISTER_FOR};
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::health::{Liveness, Readiness};
use stonefly_agent_core::registry::{Registries, Resolved, SourceResolver, Unusable};
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, DeregisterRequest, ObservationBatch, ProbeTestResult,
    RegisterRequest, RegisterResponse, Source,
};
use url::Url;
use uuid::Uuid;

use support::{OriginHttp, PausedClock, assignment, origin, profile};

const MASTER: &str = "http://origin.example/live/demo/master.m3u8";

/// The id the fake control planes mint.
const AGENT: Uuid = Uuid::from_u128(0xa1);

/// Assigns one endpoint on the first poll, then holds each poll 10 s as the server does by
/// default (its liveness timeout of 15 s less 5 s). Its clock runs 3 s behind the agent's.
struct Plane {
    clock: PausedClock,
    registered: Mutex<Vec<RegisterRequest>>,
    polls: Mutex<Vec<PollQuery>>,
    batches: Mutex<Vec<ObservationBatch>>,
    /// How long a batch takes to answer.
    batch_takes: Duration,
    /// How long a deregistration takes to reach the server: one that the agent gives up on
    /// sooner never arrives, as over a network.
    deregister_takes: Duration,
    /// Batch answers and deregistrations, as they happened, with when.
    ends: Mutex<Vec<(Duration, End)>>,
    /// Answers to the next deregistrations; 204 once they run out.
    deregister_answers: Mutex<VecDeque<Result<(), ControlError>>>,
}

/// How a call to the plane ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    BatchAnswered,
    Deregistered(Uuid),
}

impl Plane {
    fn new(clock: &PausedClock) -> Arc<Self> {
        Self::taking(clock, Duration::ZERO)
    }

    /// A plane whose batches each take `batch_takes` to answer.
    fn taking(clock: &PausedClock, batch_takes: Duration) -> Arc<Self> {
        Self::slow(clock, batch_takes, Duration::ZERO)
    }

    /// A plane whose batches each take `batch_takes` to answer, and whose deregistrations
    /// `deregister_takes` to arrive.
    fn slow(clock: &PausedClock, batch_takes: Duration, deregister_takes: Duration) -> Arc<Self> {
        Arc::new(Self {
            clock: clock.clone(),
            registered: Mutex::new(Vec::new()),
            polls: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
            batch_takes,
            deregister_takes,
            ends: Mutex::new(Vec::new()),
            deregister_answers: Mutex::new(VecDeque::new()),
        })
    }

    fn deregistrations(&self) -> Vec<Duration> {
        self.ends
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, end)| matches!(end, End::Deregistered(_)))
            .map(|(at, _)| *at)
            .collect()
    }

    fn server_time(&self) -> jiff::Timestamp {
        self.clock
            .now()
            .checked_sub(SignedDuration::from_secs(3))
            .unwrap()
    }
}

#[async_trait]
impl ControlPlane for Plane {
    async fn register(&self, request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        self.registered.lock().unwrap().push(request.clone());
        Ok(RegisterResponse {
            agent_id: AGENT,
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: self.server_time(),
            liveness_timeout: SignedDuration::from_secs(15),
        })
    }

    async fn assignments(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        let first = {
            let mut polls = self.polls.lock().unwrap();
            polls.push(query.clone());
            polls.len() == 1
        };
        if !first {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        Ok(AssignmentsResponse {
            version: "v1".to_owned(),
            server_time: self.server_time(),
            assignments: first.then(|| vec![assignment(MASTER, profile("standard"), None, &[])]),
            probe_tests: Vec::new(),
        })
    }

    async fn observations(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        self.batches.lock().unwrap().push(batch.clone());
        tokio::time::sleep(self.batch_takes).await;
        self.ends
            .lock()
            .unwrap()
            .push((self.clock.elapsed(), End::BatchAnswered));
        Ok(BatchReceipt {
            stored: batch
                .reports
                .iter()
                .map(|report| report.endpoint_id)
                .collect(),
            ..BatchReceipt::default()
        })
    }

    async fn probe_test_result(
        &self,
        _agent_id: Uuid,
        _test: Uuid,
        _result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        Ok(())
    }

    async fn deregister(&self, request: &DeregisterRequest) -> Result<(), ControlError> {
        if !self.deregister_takes.is_zero() {
            tokio::time::sleep(self.deregister_takes).await;
        }
        self.ends
            .lock()
            .unwrap()
            .push((self.clock.elapsed(), End::Deregistered(request.agent_id)));
        self.deregister_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn the_agent_registers_polls_probes_uploads_and_stops_in_order() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let http = Arc::new(OriginHttp::new(&origin, clock.clone()));
    let plane = Plane::new(&clock);
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane: plane.clone(),
        http: http.clone(),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });
    assert!(matches!(agent.health().readiness(), Readiness::NotReady(_)));
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(agent.health().readiness(), Readiness::Ready);
    assert_eq!(agent.agent_id(), Some(AGENT), "the id the server minted");

    let registered = plane.registered.lock().unwrap().clone();
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].name, "agent-in-test");
    assert_eq!(registered[0].capabilities.formats, ["hls"]);
    let polls = plane.polls.lock().unwrap().clone();
    assert_eq!(polls[0].version, None);
    assert_eq!(polls[1].version.as_deref(), Some("v1"));
    assert_eq!(polls[1].clock_offset_ms, Some(3_000));

    let batches = plane.batches.lock().unwrap().clone();
    // A round every 4 s, each sent 2 s after it: 7 batches in 30 s.
    assert!(batches.len() >= 6, "{} batches", batches.len());
    assert!(batches.iter().all(|batch| batch.agent_id == AGENT));
    let report = &batches[0].reports[0];
    assert_eq!(
        (report.endpoint_id, report.generation),
        (Uuid::from_u128(0xe1), 3)
    );
    assert_eq!(report.clock_offset, Some(SignedDuration::from_secs(3)));

    // Stopping: not ready at once, sessions stop, the rest is sent.
    let served = http.served().len();
    agent.stop().await;
    let after = plane.batches.lock().unwrap().len();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(
        plane.batches.lock().unwrap().len(),
        after,
        "nothing sent after stopping"
    );
    let stopped_at = http.served().len();
    assert!(stopped_at - served <= 4, "the sessions stopped");
    let delivered: usize = plane
        .batches
        .lock()
        .unwrap()
        .iter()
        .map(ObservationBatch::observation_count)
        .sum();
    assert!(delivered > 0);
}

#[tokio::test(start_paused = true)]
async fn a_poll_the_server_holds_keeps_the_agent_ready() {
    // The plane holds each poll 10 s and the agent polls again at once: readiness never lapses
    // through quiet holds (a hold longer than the liveness timeout is the health unit tests').
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let plane = Plane::new(&clock);
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane: plane.clone(),
        http: Arc::new(OriginHttp::new(&origin, clock.clone())),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut not_ready = Vec::new();
    for second in 1..=120 {
        if let Readiness::NotReady(why) = agent.health().readiness() {
            not_ready.push((second, why));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(plane.polls.lock().unwrap().len() >= 5);
    assert_eq!(not_ready, [], "not ready while polls were held");
    agent.stop().await;
}

/// Registers, then panics on the first assignments poll: a bug in polling.
struct Panicking;

#[async_trait]
impl ControlPlane for Panicking {
    async fn register(&self, _request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        Ok(RegisterResponse {
            agent_id: AGENT,
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: jiff::Timestamp::UNIX_EPOCH,
            liveness_timeout: SignedDuration::from_secs(15),
        })
    }

    async fn assignments(&self, _query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        panic!("a bug in the assignments poll");
    }

    async fn observations(&self, _batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        Ok(BatchReceipt::default())
    }

    async fn probe_test_result(
        &self,
        _agent_id: Uuid,
        _test: Uuid,
        _result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        Ok(())
    }

    async fn deregister(&self, _request: &DeregisterRequest) -> Result<(), ControlError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_part_that_ends_outside_shutdown_fails_the_agent() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane: Arc::new(Panicking),
        http: Arc::new(OriginHttp::new(&origin, clock.clone())),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });
    let why = tokio::time::timeout(Duration::from_secs(10), agent.failed())
        .await
        .expect("the agent did not notice its assignments poll had ended");
    assert!(why.contains("assignments poll"), "{why}");
    assert!(why.contains("panicked"), "{why}");
    assert!(matches!(agent.health().liveness(), Liveness::Broken(_)));
    assert!(matches!(agent.health().readiness(), Readiness::NotReady(_)));
    // Stopping still stops in order, and says the agent failed, so the process exits non-zero.
    let stopped = agent.stop().await;
    assert_eq!(stopped.as_deref(), Some(why.as_str()));
}

#[tokio::test(start_paused = true)]
async fn stopping_is_not_a_failure() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let plane = Plane::new(&clock);
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane,
        http: Arc::new(OriginHttp::new(&origin, clock.clone())),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });
    tokio::time::sleep(Duration::from_secs(10)).await;
    let health = agent.health();
    assert_eq!(agent.stop().await, None);
    assert_eq!(health.liveness(), Liveness::Alive);
}

/// Starts an agent on `plane` probing one endpoint of 1 s segments (so observations always
/// wait for their batch), lets it run 10 s, and stops it; how long the stop took.
async fn run_and_stop(
    plane: &Arc<Plane>,
    clock: &PausedClock,
    settings: AgentSettings,
) -> Duration {
    let origin = origin(1, clock);
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane: plane.clone(),
        http: Arc::new(OriginHttp::new(&origin, clock.clone())),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin()),
        settings,
    });
    tokio::time::sleep(Duration::from_secs(10)).await;
    let started = tokio::time::Instant::now();
    // Paused time: a stop that never ends fails here at once.
    let stopped = tokio::time::timeout(Duration::from_secs(120), agent.stop()).await;
    assert_eq!(stopped, Ok(None), "the stop ended, not as a failure");
    started.elapsed()
}

#[tokio::test(start_paused = true)]
async fn a_graceful_stop_deregisters_once_after_the_final_flush() {
    let clock = PausedClock::new();
    // Each batch takes 300 ms to answer: a deregistration sent beside the final batch would
    // reach the server before that batch's answer, and the server would refuse the batch.
    let plane = Plane::taking(&clock, Duration::from_millis(300));
    run_and_stop(&plane, &clock, AgentSettings::default()).await;
    let ends = plane.ends.lock().unwrap().clone();
    let (deregistered_at, last) = ends.last().cloned().unwrap();
    assert_eq!(last, End::Deregistered(AGENT), "{ends:?}");
    assert_eq!(plane.deregistrations().len(), 1, "{ends:?}");
    let flushed: Vec<Duration> = ends
        .iter()
        .filter(|(at, end)| *end == End::BatchAnswered && *at > Duration::from_secs(10))
        .map(|(at, _)| *at)
        .collect();
    assert!(!flushed.is_empty(), "no final flush: {ends:?}");
    assert!(flushed.iter().all(|at| *at <= deregistered_at), "{ends:?}");
}

#[tokio::test(start_paused = true)]
async fn deregistration_retries_a_5xx_briefly_then_gives_up_within_the_grace() {
    let refusing = |plane: &Plane| {
        plane.deregister_answers.lock().unwrap().extend(
            (0..1_000).map(|_| Err(ControlError::Unavailable("503 unavailable".to_owned()))),
        );
    };
    let clock = PausedClock::new();
    let plane = Plane::new(&clock);
    refusing(&plane);
    let took = run_and_stop(&plane, &clock, AgentSettings::default()).await;
    let attempts = plane.deregistrations();
    assert!(attempts.len() >= 3, "{attempts:?}");
    assert!(
        took <= DEREGISTER_FOR + Duration::from_millis(500),
        "took {took:?}: {attempts:?}"
    );
    // A shorter shutdown grace ends the retries sooner.
    let clock = PausedClock::new();
    let plane = Plane::new(&clock);
    refusing(&plane);
    let settings = AgentSettings {
        shutdown_grace: Duration::from_secs(1),
        ..AgentSettings::default()
    };
    let took = run_and_stop(&plane, &clock, settings).await;
    assert!(took <= Duration::from_millis(1_100), "took {took:?}");
    assert!(!plane.deregistrations().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_5xx_then_a_204_deregisters_and_a_404_or_401_ends_it_at_once() {
    let clock = PausedClock::new();
    let plane = Plane::new(&clock);
    plane.deregister_answers.lock().unwrap().extend([
        Err(ControlError::Unavailable("connection refused".to_owned())),
        Err(ControlError::Unavailable("502 bad gateway".to_owned())),
    ]);
    run_and_stop(&plane, &clock, AgentSettings::default()).await;
    assert_eq!(plane.deregistrations().len(), 3, "two 5xx, then 204");
    // The server no longer counts the agent live: nothing is left to hand over.
    for answer in [ControlError::UnknownAgent, ControlError::Unauthenticated] {
        let clock = PausedClock::new();
        let plane = Plane::new(&clock);
        plane
            .deregister_answers
            .lock()
            .unwrap()
            .push_back(Err(answer.clone()));
        run_and_stop(&plane, &clock, AgentSettings::default()).await;
        assert_eq!(plane.deregistrations().len(), 1, "{answer:?}");
    }
}

/// A `static` resolver whose first answer asks to be resolved again after 10 s, and which never
/// answers after that: the session refreshing its source then hangs, deaf to the stop, as one
/// waiting on a playback API that never answers would.
#[derive(Default)]
struct Hanging {
    calls: AtomicU32,
}

#[async_trait]
impl SourceResolver for Hanging {
    fn kind(&self) -> &'static str {
        "static"
    }

    async fn resolve(&self, _source: &Source) -> Result<Resolved, Unusable> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Resolved {
                url: Url::parse(MASTER).unwrap(),
                refresh_after: Some(Duration::from_secs(10)),
            });
        }
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_slowed_by_its_sessions_and_its_drain_still_deregisters_within_the_grace() {
    // The session hangs on its resolver from about 12 s, so the supervisor waits its 5 s for it
    // and it holds the uploader's queue open; the control plane takes 20 s to answer a batch,
    // so at the stop one is on its way and the reads since are held. Waited out in turn, the
    // stages before deregistration take more than the whole grace. Deregistration keeps the
    // last DEREGISTER_FOR of it all the same, and the stop ends within it, which the pod's
    // grace period counts on.
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let plane = Plane::slow(&clock, Duration::from_secs(20), Duration::from_millis(100));
    let resolver = Arc::new(Hanging::default());
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane: plane.clone(),
        http: Arc::new(OriginHttp::new(&origin, clock.clone())),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin().with_source(resolver.clone())),
        settings: AgentSettings::default(),
    });
    tokio::time::sleep(Duration::from_secs(13)).await;
    assert_eq!(
        resolver.calls.load(Ordering::SeqCst),
        2,
        "the session hangs"
    );
    let started = clock.elapsed();
    // Paused time: a stop that never ends fails here at once.
    let stopped = tokio::time::timeout(Duration::from_secs(120), agent.stop()).await;
    assert_eq!(stopped, Ok(None), "the stop ended, not as a failure");
    let took = clock.elapsed() - started;
    let grace = AgentSettings::default().shutdown_grace;
    let ends = plane.ends.lock().unwrap().clone();
    let deregistered = plane.deregistrations();
    assert_eq!(deregistered.len(), 1, "took {took:?}: {ends:?}");
    assert!(took <= grace, "took {took:?}");
    // The stages ended by the grace less DEREGISTER_FOR, and the call went at once.
    assert!(
        deregistered[0] - started <= grace - DEREGISTER_FOR + Duration::from_millis(100),
        "deregistered {:?} into the stop: {ends:?}",
        deregistered[0] - started
    );
}
