//! The whole agent in process, on paused time: it registers with what its registries hold,
//! long polls, probes what it is assigned through the session port, uploads what it sees with
//! its clock offset, is ready while it polls, and stops in order, sending what it holds.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::SignedDuration;
use stonefly_agent_core::agent::{Agent, AgentParts, AgentSettings, new_agent_id};
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::health::{Liveness, Readiness};
use stonefly_agent_core::registry::Registries;
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, ObservationBatch, ProbeTestResult, RegisterRequest,
    RegisterResponse,
};
use uuid::Uuid;

use support::{OriginHttp, PausedClock, assignment, origin, profile};

const MASTER: &str = "http://origin.example/live/demo/master.m3u8";

/// Assigns one endpoint on the first poll, then holds each poll 25 s as the server does.
/// Its clock runs 3 s behind the agent's.
struct Plane {
    clock: PausedClock,
    registered: Mutex<Vec<RegisterRequest>>,
    polls: Mutex<Vec<PollQuery>>,
    batches: Mutex<Vec<ObservationBatch>>,
}

impl Plane {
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
            agent_id: request.agent_id,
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
            tokio::time::sleep(Duration::from_secs(25)).await;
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
}

#[tokio::test(start_paused = true)]
async fn the_agent_registers_polls_probes_uploads_and_stops_in_order() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let http = Arc::new(OriginHttp::new(&origin, clock.clone()));
    let plane = Arc::new(Plane {
        clock: clock.clone(),
        registered: Mutex::new(Vec::new()),
        polls: Mutex::new(Vec::new()),
        batches: Mutex::new(Vec::new()),
    });
    let agent_id = new_agent_id();
    assert_eq!(agent_id.get_version_num(), 4);
    assert_ne!(agent_id, new_agent_id());
    let agent = Agent::start(AgentParts {
        agent_id,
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
    assert_eq!(agent.agent_id(), agent_id);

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
    assert!(batches.iter().all(|batch| batch.agent_id == agent_id));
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
async fn a_poll_the_server_holds_longer_than_the_liveness_timeout_keeps_the_agent_ready() {
    // The plane holds each poll 25 s, its liveness timeout is 15 s: readiness keyed on the
    // last answer alone would fail for 10 s of every quiet hold.
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let plane = Arc::new(Plane {
        clock: clock.clone(),
        registered: Mutex::new(Vec::new()),
        polls: Mutex::new(Vec::new()),
        batches: Mutex::new(Vec::new()),
    });
    let agent = Agent::start(AgentParts {
        agent_id: new_agent_id(),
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
    async fn register(&self, request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        Ok(RegisterResponse {
            agent_id: request.agent_id,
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
}

#[tokio::test(start_paused = true)]
async fn a_part_that_ends_outside_shutdown_fails_the_agent() {
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let agent = Agent::start(AgentParts {
        agent_id: new_agent_id(),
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
    let plane = Arc::new(Plane {
        clock: clock.clone(),
        registered: Mutex::new(Vec::new()),
        polls: Mutex::new(Vec::new()),
        batches: Mutex::new(Vec::new()),
    });
    let agent = Agent::start(AgentParts {
        agent_id: new_agent_id(),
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
