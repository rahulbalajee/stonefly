//! Registration and the agent's id, on paused time, against a fake control plane that mints an
//! id at each registration and can forget one (it then answers `unknown_agent`, as after the
//! engine forgot the agent or it deregistered): every request goes under the latest id; a poll
//! query or a batch already built goes again under the new one; a poll and an upload refused
//! together register once; `too_many_agents` is retried with backoff; a held poll ending in
//! 401 is any other 401; and the reports of a forgotten registration are fenced, never counted
//! as delivered.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

mod support;

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use stonefly_agent_core::agent::{Agent, AgentParts, AgentSettings};
use stonefly_agent_core::assignments::{poll_assignments, register};
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::health::{Health, Readiness};
use stonefly_agent_core::link::{Link, Registered};
use stonefly_agent_core::registry::Registries;
use stonefly_agent_core::sink::{Item, ObservationSink, Observed};
use stonefly_agent_core::supervisor::{Event, Fence};
use stonefly_agent_core::uploader::{Uploader, UploaderSettings};
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, Capabilities, DeregisterRequest, Failure, FailureKind,
    FencedEndpoint, ObservationBatch, ProbeTestOutcome, ProbeTestResult, RegisterRequest,
    RegisterResponse, Sample, SampleOutcome, StaleGeneration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use support::{OriginHttp, PausedClock, origin};

const ENDPOINT: Uuid = Uuid::from_u128(0xe1);
const A1: Uuid = Uuid::from_u128(0xa1);
const A2: Uuid = Uuid::from_u128(0xa2);

/// A call the plane answered (or refused), in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    /// A registration, with the id minted.
    Registered(Uuid),
    /// A registration refused with `too_many_agents`.
    AtCapacity,
    Poll {
        agent: Uuid,
        version: Option<String>,
    },
    Batch {
        agent: Uuid,
        batch: Uuid,
        generations: Vec<i64>,
    },
    Result {
        agent: Uuid,
    },
    Deregister(Uuid),
}

/// Mints `0xa1`, `0xa2`, ... at each registration and answers `unknown_agent` for an id it has
/// forgotten. Endpoint `0xe1` is held by `owner` at a generation; a report of it under another
/// agent or generation is fenced as ingestion fences it.
struct Plane {
    clock: PausedClock,
    calls: Mutex<Vec<(Duration, Call)>>,
    minted: Mutex<u128>,
    forgotten: Mutex<HashSet<Uuid>>,
    /// How long a registration takes to answer.
    register_takes: Duration,
    /// How many registrations to refuse with `too_many_agents` before minting.
    at_capacity: Mutex<u32>,
    /// Polls answered after a hold, in turn: `Ok` with a new version, or the error. Past the
    /// script, a poll is held until the test ends.
    polls: Mutex<VecDeque<(Duration, Result<(), ControlError>)>>,
    owner: Mutex<Option<(Uuid, i64)>>,
    /// The liveness timeout each registration states.
    liveness: Mutex<SignedDuration>,
    /// Each poll's timeout, as the agent set it.
    timeouts: Mutex<Vec<Duration>>,
}

impl Plane {
    fn new(register_takes: Duration) -> Arc<Self> {
        Arc::new(Self {
            clock: PausedClock::new(),
            calls: Mutex::new(Vec::new()),
            minted: Mutex::new(0xa0),
            forgotten: Mutex::new(HashSet::new()),
            register_takes,
            at_capacity: Mutex::new(0),
            polls: Mutex::new(VecDeque::new()),
            owner: Mutex::new(None),
            liveness: Mutex::new(SignedDuration::from_secs(15)),
            timeouts: Mutex::new(Vec::new()),
        })
    }

    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap()
            .push((self.clock.elapsed(), call));
    }

    fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, call)| call.clone())
            .collect()
    }

    fn times_of(&self, wanted: impl Fn(&Call) -> bool) -> Vec<Duration> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, call)| wanted(call))
            .map(|(at, _)| *at)
            .collect()
    }

    fn registrations(&self) -> usize {
        self.calls()
            .iter()
            .filter(|call| matches!(call, Call::Registered(_)))
            .count()
    }

    fn forget(&self, agent: Uuid) {
        self.forgotten.lock().unwrap().insert(agent);
    }

    fn known(&self, agent: Uuid) -> Result<(), ControlError> {
        if self.forgotten.lock().unwrap().contains(&agent) {
            Err(ControlError::UnknownAgent)
        } else {
            Ok(())
        }
    }

    fn script_polls(&self, polls: Vec<(Duration, Result<(), ControlError>)>) {
        self.polls.lock().unwrap().extend(polls);
    }
}

#[async_trait]
impl ControlPlane for Plane {
    async fn register(&self, _request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        tokio::time::sleep(self.register_takes).await;
        {
            let mut refusals = self.at_capacity.lock().unwrap();
            if *refusals > 0 {
                *refusals -= 1;
                drop(refusals);
                self.record(Call::AtCapacity);
                return Err(ControlError::TooManyAgents(
                    "this agent token already has 16 live agents".to_owned(),
                ));
            }
        }
        let agent_id = {
            let mut minted = self.minted.lock().unwrap();
            *minted += 1;
            Uuid::from_u128(*minted)
        };
        self.record(Call::Registered(agent_id));
        Ok(RegisterResponse {
            agent_id,
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: self.clock.now(),
            liveness_timeout: *self.liveness.lock().unwrap(),
        })
    }

    async fn assignments(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        self.timeouts.lock().unwrap().push(query.timeout);
        self.record(Call::Poll {
            agent: query.agent_id,
            version: query.version.clone(),
        });
        self.known(query.agent_id)?;
        let next = self.polls.lock().unwrap().pop_front();
        let Some((hold, answer)) = next else {
            return std::future::pending().await;
        };
        tokio::time::sleep(hold).await;
        answer?;
        Ok(AssignmentsResponse {
            version: format!("v{}", self.calls.lock().unwrap().len()),
            server_time: self.clock.now(),
            assignments: Some(Vec::new()),
            probe_tests: Vec::new(),
        })
    }

    async fn observations(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        self.record(Call::Batch {
            agent: batch.agent_id,
            batch: batch.batch_id,
            generations: batch
                .reports
                .iter()
                .map(|report| report.generation)
                .collect(),
        });
        self.known(batch.agent_id)?;
        let owner = *self.owner.lock().unwrap();
        let mut receipt = BatchReceipt::default();
        let mut fenced = Vec::new();
        for report in &batch.reports {
            if owner == Some((batch.agent_id, report.generation)) {
                receipt.stored.push(report.endpoint_id);
            } else {
                fenced.push(FencedEndpoint {
                    endpoint_id: report.endpoint_id,
                    current_generation: owner.map(|(_, generation)| generation),
                });
            }
        }
        if fenced.is_empty() {
            Ok(receipt)
        } else {
            Err(ControlError::StaleGeneration(Box::new(
                StaleGeneration::new(fenced, receipt),
            )))
        }
    }

    async fn deregister(&self, request: &DeregisterRequest) -> Result<(), ControlError> {
        self.record(Call::Deregister(request.agent_id));
        self.known(request.agent_id)
    }

    async fn probe_test_result(
        &self,
        agent_id: Uuid,
        _test: Uuid,
        _result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        self.record(Call::Result { agent: agent_id });
        self.known(agent_id)
    }
}

fn link(plane: &Arc<Plane>) -> Arc<Link> {
    Arc::new(Link::new(
        plane.clone(),
        Arc::new(plane.clock.clone()),
        RegisterRequest {
            name: "agent-1".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: 1,
            capabilities: Capabilities::default(),
        },
        ClockOffset::default(),
    ))
}

fn result() -> ProbeTestResult {
    ProbeTestResult {
        started_at: Timestamp::constant(1_800_000_000, 0),
        requests: Vec::new(),
        outcome: ProbeTestOutcome::Failed(Failure {
            kind: FailureKind::Timeout,
            status: None,
            detail: "no answer".to_owned(),
        }),
    }
}

fn observed(generation: i64, sequence: u64, at: Timestamp) -> Observed {
    Observed {
        endpoint_id: ENDPOINT,
        generation,
        item: Item::Sample(Sample {
            rendition: "360p/index.m3u8".to_owned(),
            sequence,
            started_at: at,
            segment_duration: SignedDuration::from_secs(4),
            outcome: SampleOutcome::Downloaded {
                time_to_first_byte: SignedDuration::from_millis(40),
                total: SignedDuration::from_millis(300),
                bytes: 500_000,
            },
            request: None,
        }),
        clock_offset: None,
    }
}

#[tokio::test(start_paused = true)]
async fn every_request_goes_under_the_id_the_server_minted() {
    let plane = Plane::new(Duration::ZERO);
    plane.script_polls(vec![(Duration::ZERO, Ok(()))]);
    let link = link(&plane);
    assert_eq!(link.agent_id(), None, "no id before registering");
    let registered = link.register().await.unwrap();
    assert_eq!(
        registered,
        Registered {
            agent_id: A1,
            epoch: 1
        }
    );
    // Registering again at start changes nothing: the process has its id.
    assert_eq!(link.register().await.unwrap(), registered);
    link.poll(Some("v7")).await.unwrap();
    link.send_batch(Uuid::from_u128(0xb1), Vec::new())
        .await
        .unwrap();
    link.send_probe_test_result(Uuid::from_u128(0x7e57), &result())
        .await
        .unwrap();
    assert_eq!(
        plane.calls(),
        [
            Call::Registered(A1),
            Call::Poll {
                agent: A1,
                version: Some("v7".to_owned())
            },
            Call::Batch {
                agent: A1,
                batch: Uuid::from_u128(0xb1),
                generations: Vec::new()
            },
            Call::Result { agent: A1 },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn after_unknown_agent_a_poll_is_built_again_under_the_new_id_for_the_whole_set() {
    let plane = Plane::new(Duration::ZERO);
    plane.script_polls(vec![(Duration::ZERO, Ok(()))]);
    let link = link(&plane);
    link.register().await.unwrap();
    plane.forget(A1);
    // The version names the forgotten agent's set; '+' as the server's withheld digest has it.
    link.poll(Some("v7+3fa2")).await.unwrap();
    assert_eq!(
        plane.calls(),
        [
            Call::Registered(A1),
            Call::Poll {
                agent: A1,
                version: Some("v7+3fa2".to_owned())
            },
            Call::Registered(A2),
            Call::Poll {
                agent: A2,
                version: None
            },
        ]
    );
    assert_eq!(
        link.registered().map(|r| (r.agent_id, r.epoch)),
        Some((A2, 2))
    );
    // From now on every request goes under the new id.
    link.send_probe_test_result(Uuid::from_u128(0x7e57), &result())
        .await
        .unwrap();
    assert_eq!(plane.calls().last(), Some(&Call::Result { agent: A2 }));
}

#[tokio::test(start_paused = true)]
async fn a_batch_already_built_goes_again_under_the_new_id_with_its_batch_id() {
    let plane = Plane::new(Duration::ZERO);
    let link = link(&plane);
    link.register().await.unwrap();
    plane.forget(A1);
    let batch = Uuid::from_u128(0xb7);
    link.send_batch(batch, Vec::new()).await.unwrap();
    link.send_probe_test_result(Uuid::from_u128(0x7e57), &result())
        .await
        .unwrap();
    assert_eq!(
        plane.calls()[1..],
        [
            Call::Batch {
                agent: A1,
                batch,
                generations: Vec::new()
            },
            Call::Registered(A2),
            Call::Batch {
                agent: A2,
                batch,
                generations: Vec::new()
            },
            Call::Result { agent: A2 },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_probe_test_result_refused_as_unknown_goes_again_under_the_new_id() {
    let plane = Plane::new(Duration::ZERO);
    let link = link(&plane);
    link.register().await.unwrap();
    plane.forget(A1);
    link.send_probe_test_result(Uuid::from_u128(0x7e57), &result())
        .await
        .unwrap();
    assert_eq!(
        plane.calls()[1..],
        [
            Call::Result { agent: A1 },
            Call::Registered(A2),
            Call::Result { agent: A2 },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_poll_and_an_upload_refused_together_register_once() {
    // A registration takes a second, so both calls are refused before either has registered.
    let plane = Plane::new(Duration::from_secs(1));
    plane.script_polls(vec![(Duration::ZERO, Ok(()))]);
    let link = link(&plane);
    link.register().await.unwrap();
    plane.forget(A1);
    let (polled, sent) = tokio::join!(
        link.poll(Some("v1")),
        link.send_batch(Uuid::from_u128(0xb1), Vec::new())
    );
    polled.unwrap();
    sent.unwrap();
    assert_eq!(plane.registrations(), 2, "{:?}", plane.calls());
    let calls = plane.calls();
    assert!(calls.contains(&Call::Poll {
        agent: A2,
        version: None
    }));
    assert!(calls.contains(&Call::Batch {
        agent: A2,
        batch: Uuid::from_u128(0xb1),
        generations: Vec::new()
    }));
    assert_eq!(link.registered().map(|r| r.epoch), Some(2));
}

#[tokio::test(start_paused = true)]
async fn a_call_refused_under_a_registration_already_replaced_takes_the_newer_id() {
    let plane = Plane::new(Duration::ZERO);
    let link = link(&plane);
    link.register().await.unwrap();
    plane.forget(A1);
    let renewed = link.register_replacing(1).await.unwrap();
    assert_eq!(renewed.agent_id, A2);
    // Another call sent under epoch 1 is refused late: it takes A2 and mints nothing.
    assert_eq!(link.register_replacing(1).await.unwrap(), renewed);
    assert_eq!(plane.registrations(), 2);
    // Refused under epoch 2, it does register.
    plane.forget(A2);
    assert_eq!(
        link.register_replacing(2).await.unwrap(),
        Registered {
            agent_id: Uuid::from_u128(0xa3),
            epoch: 3
        }
    );
}

#[tokio::test(start_paused = true)]
async fn too_many_agents_at_start_is_retried_with_backoff_until_a_slot_frees() {
    let plane = Plane::new(Duration::ZERO);
    *plane.at_capacity.lock().unwrap() = 3;
    let link = link(&plane);
    let health = Health::default();
    let stop = CancellationToken::new();
    let registering = tokio::spawn({
        let (link, health, stop) = (link.clone(), health.clone(), stop.clone());
        async move { register(&link, &health, &stop).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let Readiness::NotReady(why) = health.readiness() else {
        panic!("ready while refused");
    };
    assert!(why.contains("too_many_agents"), "{why}");
    assert!(
        tokio::time::timeout(Duration::from_secs(60), registering)
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(link.agent_id(), Some(A1), "one agent minted");
    let attempts = plane.times_of(|call| matches!(call, Call::AtCapacity | Call::Registered(_)));
    let waits: Vec<Duration> = attempts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    for (wait, step) in waits.iter().zip([1, 2, 4]) {
        let step = Duration::from_secs(step);
        assert!(*wait >= step / 2 && *wait <= step, "{waits:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn too_many_agents_after_unknown_agent_waits_as_registration_does() {
    let plane = Plane::new(Duration::ZERO);
    plane.script_polls(vec![(Duration::ZERO, Ok(()))]);
    let link = link(&plane);
    let health = Health::default();
    let stop = CancellationToken::new();
    assert!(register(&link, &health, &stop).await);
    plane.forget(A1);
    *plane.at_capacity.lock().unwrap() = 6;
    let (events, _received) = mpsc::unbounded_channel();
    let polling = tokio::spawn(poll_assignments(
        link.clone(),
        events,
        health.clone(),
        stop.clone(),
    ));
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(link.agent_id(), Some(A2));
    let attempts = plane.times_of(|call| matches!(call, Call::AtCapacity | Call::Registered(_)));
    // The first registration, six refusals, then the one minting A2.
    assert_eq!(attempts.len(), 8, "{:?}", plane.calls());
    let waits: Vec<Duration> = attempts[1..]
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect();
    // Growing past the poll's own 5 s cap: a token at its cap is not asked every few seconds.
    for (wait, step) in waits.iter().zip([1, 2, 4, 8, 16, 30]) {
        let step = Duration::from_secs(step);
        assert!(*wait >= step / 2 && *wait <= step, "{waits:?}");
    }
    stop.cancel();
    polling.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_held_poll_ending_in_401_is_like_any_other_401() {
    // The server holds the poll, then finds the token revoked: 401 at the end of the hold.
    let plane = Plane::new(Duration::ZERO);
    plane.script_polls(vec![
        (Duration::from_secs(10), Err(ControlError::Unauthenticated)),
        (Duration::ZERO, Err(ControlError::Unauthenticated)),
        (Duration::ZERO, Ok(())),
    ]);
    let link = link(&plane);
    let health = Health::default();
    let stop = CancellationToken::new();
    assert!(register(&link, &health, &stop).await);
    let (events, _received) = mpsc::unbounded_channel();
    let polling = tokio::spawn(poll_assignments(
        link.clone(),
        events,
        health.clone(),
        stop.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(10_100)).await;
    let Readiness::NotReady(why) = health.readiness() else {
        panic!("ready after a 401");
    };
    assert!(why.contains("401"), "{why}");
    tokio::time::sleep(Duration::from_secs(10)).await;
    // Neither 401 made the agent register again: the token is what is refused, and a new
    // registration would be refused the same way. Each poll after one came within the
    // poll's own backoff.
    assert_eq!(plane.registrations(), 1, "{:?}", plane.calls());
    let polls = plane.times_of(|call| matches!(call, Call::Poll { .. }));
    assert_eq!(polls.len(), 4, "{:?}", plane.calls());
    assert!(
        polls[1] - Duration::from_secs(10) <= Duration::from_secs(1),
        "{polls:?}"
    );
    assert!(polls[2] - polls[1] <= Duration::from_secs(2), "{polls:?}");
    assert_eq!(health.readiness(), Readiness::Ready);
    stop.cancel();
    polling.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_agent_has_no_id_until_the_server_mints_one() {
    let plane = Plane::new(Duration::from_secs(3_600));
    let clock = PausedClock::new();
    let origin = origin(4, &clock);
    let agent = Agent::start(AgentParts {
        name: "agent-in-test".to_owned(),
        plane: plane.clone(),
        http: Arc::new(OriginHttp::new(&origin, clock.clone())),
        clock: Arc::new(clock.clone()),
        registries: Arc::new(Registries::builtin()),
        settings: AgentSettings::default(),
    });
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(agent.agent_id(), None);
    assert!(matches!(agent.health().readiness(), Readiness::NotReady(_)));
    assert_eq!(plane.calls(), [], "nothing is sent before registering");
    agent.stop().await;
    assert_eq!(plane.calls(), [], "and nothing to deregister");
}

#[tokio::test(start_paused = true)]
async fn once_deregistered_a_call_answered_unknown_agent_registers_no_new_agent() {
    // From its deregistration on, the server answers this agent unknown_agent, and so it
    // answers a batch or a probe test's result that is still on its way. Registering again
    // then would make a live agent the engine hands endpoints to while the process exits,
    // which then wait out the liveness timeout: what deregistering was for.
    let plane = Plane::new(Duration::ZERO);
    let link = link(&plane);
    link.register().await.unwrap();
    assert_eq!(link.deregister().await.unwrap(), Some(A1));
    plane.forget(A1);
    let batch = link.send_batch(Uuid::from_u128(0xb1), Vec::new()).await;
    assert!(
        matches!(batch, Err(ControlError::UnknownAgent)),
        "{batch:?}"
    );
    let result = link
        .send_probe_test_result(Uuid::from_u128(0x7e57), &result())
        .await;
    assert!(
        matches!(result, Err(ControlError::UnknownAgent)),
        "{result:?}"
    );
    let poll = link.poll(None).await;
    assert!(matches!(poll, Err(ControlError::UnknownAgent)), "{poll:?}");
    assert_eq!(plane.registrations(), 1, "{:?}", plane.calls());
    assert_eq!(link.agent_id(), Some(A1));
}

#[tokio::test(start_paused = true)]
async fn the_reports_of_a_forgotten_registration_are_fenced_never_delivered() {
    let plane = Plane::new(Duration::ZERO);
    *plane.owner.lock().unwrap() = Some((A1, 3));
    let link = link(&plane);
    link.register().await.unwrap();
    let (sink, receiver) = ObservationSink::channel(1_000);
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let uploader = Uploader::new(link.clone(), events_tx, UploaderSettings::default());
    let stop = CancellationToken::new();
    let task = tokio::spawn(uploader.clone().run(receiver, stop.clone()));
    let clock = plane.clock.clone();

    assert!(sink.emit(observed(3, 0, clock.now())));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(uploader.stats().delivered, 1);

    // The server forgets A1 (the engine has not moved the endpoint yet, so A1 still holds it
    // at generation 3). The next batch is refused unknown_agent, goes again under A2, and is
    // fenced at the generation still current: nothing of it was stored.
    plane.forget(A1);
    assert!(sink.emit(observed(3, 1, clock.now())));
    assert!(sink.emit(observed(3, 2, clock.now())));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let Ok(Event::Fenced(fence)) = events.try_recv() else {
        panic!("the session was not told");
    };
    assert_eq!(
        fence,
        Fence {
            endpoint_id: ENDPOINT,
            refused: 3,
            current_generation: Some(3)
        }
    );
    // What the old session still emits is dropped before it is sent.
    assert!(sink.emit(observed(3, 3, clock.now())));
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The engine gives A2 the endpoint under a new generation; its session's reports land.
    *plane.owner.lock().unwrap() = Some((A2, 4));
    assert!(sink.emit(observed(4, 4, clock.now())));
    tokio::time::sleep(Duration::from_secs(3)).await;
    stop.cancel();
    task.await.unwrap();

    let stats = uploader.stats();
    assert_eq!(
        (stats.delivered, stats.fenced, stats.dropped),
        (2, 3, 0),
        "{stats:?}"
    );
    let batches: Vec<(Uuid, Vec<i64>)> = plane
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Batch {
                agent, generations, ..
            } => Some((agent, generations)),
            Call::Registered(_)
            | Call::AtCapacity
            | Call::Poll { .. }
            | Call::Result { .. }
            | Call::Deregister(_) => None,
        })
        .collect();
    assert_eq!(
        batches,
        [(A1, vec![3]), (A1, vec![3]), (A2, vec![3]), (A2, vec![4]),]
    );
}

#[tokio::test(start_paused = true)]
async fn a_batch_whose_registration_is_refused_for_the_cap_waits_and_keeps_its_batch_id() {
    let plane = Plane::new(Duration::ZERO);
    let link = link(&plane);
    link.register().await.unwrap();
    plane.forget(A1);
    *plane.at_capacity.lock().unwrap() = 2;
    // The engine has given the endpoint to the agent's next registration.
    *plane.owner.lock().unwrap() = Some((A2, 4));
    let (sink, receiver) = ObservationSink::channel(1_000);
    let (events, _events) = mpsc::unbounded_channel();
    let uploader = Uploader::new(link, events, UploaderSettings::default());
    let stop = CancellationToken::new();
    let task = tokio::spawn(uploader.clone().run(receiver, stop.clone()));
    assert!(sink.emit(observed(4, 0, plane.clock.now())));
    tokio::time::sleep(Duration::from_secs(30)).await;
    stop.cancel();
    task.await.unwrap();
    let stats = uploader.stats();
    assert_eq!((stats.delivered, stats.dropped), (1, 0), "{stats:?}");
    let batches: Vec<(Uuid, Uuid)> = plane
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Batch { agent, batch, .. } => Some((agent, batch)),
            Call::Registered(_)
            | Call::AtCapacity
            | Call::Poll { .. }
            | Call::Result { .. }
            | Call::Deregister(_) => None,
        })
        .collect();
    // Refused unknown twice while the cap held, then sent under A2: one batch id throughout.
    assert_eq!(
        batches.iter().map(|(agent, _)| *agent).collect::<Vec<_>>(),
        [A1, A1, A1, A2]
    );
    assert!(batches.iter().all(|(_, batch)| *batch == batches[0].1));
}

#[tokio::test(start_paused = true)]
async fn polls_go_out_again_at_once_with_a_timeout_past_the_servers_hold() {
    // A liveness timeout of 30 s: the server may hold a poll up to 25 s.
    let plane = Plane::new(Duration::ZERO);
    *plane.liveness.lock().unwrap() = SignedDuration::from_secs(30);
    plane.script_polls(vec![
        (Duration::from_secs(25), Ok(())),
        (Duration::from_secs(25), Ok(())),
        (Duration::ZERO, Ok(())),
    ]);
    let link = link(&plane);
    let health = Health::default();
    let stop = CancellationToken::new();
    assert!(register(&link, &health, &stop).await);
    let (events, _received) = mpsc::unbounded_channel();
    let polling = tokio::spawn(poll_assignments(
        link.clone(),
        events,
        health.clone(),
        stop.clone(),
    ));
    tokio::time::sleep(Duration::from_secs(60)).await;
    // Held polls are no heartbeat: each answer is followed by the next poll at once.
    let polls = plane.times_of(|call| matches!(call, Call::Poll { .. }));
    assert_eq!(
        polls,
        [0, 25, 50, 50].map(Duration::from_secs),
        "{:?}",
        plane.calls()
    );
    // Each may wait 10 s past the longest hold the stated liveness timeout allows.
    assert!(
        plane
            .timeouts
            .lock()
            .unwrap()
            .iter()
            .all(|timeout| *timeout == Duration::from_secs(35))
    );
    stop.cancel();
    polling.await.unwrap();

    // A configured timeout is used when it is long enough for the stated liveness timeout.
    for (configured, used) in [(40, 40), (27, 27), (26, 35)] {
        let plane = Plane::new(Duration::ZERO);
        *plane.liveness.lock().unwrap() = SignedDuration::from_secs(30);
        plane.script_polls(vec![(Duration::ZERO, Ok(()))]);
        let link = Link::new(
            plane.clone(),
            Arc::new(plane.clock.clone()),
            RegisterRequest {
                name: "agent-1".to_owned(),
                agent_version: "0.1.0".to_owned(),
                protocol_version: 1,
                capabilities: Capabilities::default(),
            },
            ClockOffset::default(),
        )
        .with_poll_timeout(Some(Duration::from_secs(configured)));
        // Before registering, the default liveness timeout (15 s) is all the agent knows.
        link.register().await.unwrap();
        link.poll(None).await.unwrap();
        assert_eq!(
            *plane.timeouts.lock().unwrap(),
            [Duration::from_secs(used)],
            "configured {configured} s"
        );
    }
}
