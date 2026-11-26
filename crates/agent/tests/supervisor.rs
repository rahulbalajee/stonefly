//! The supervisor against a scripted fake control plane, on paused time: sessions start, stop
//! and restart as the assignments long poll changes the set, a fenced session stops, the poll
//! sends back the version it holds and its clock offset, and an agent the server forgot
//! registers again.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use stonefly_agent_core::assignments::{poll_assignments, register};
use stonefly_agent_core::clock::ClockOffset;
use stonefly_agent_core::control::{ControlError, ControlPlane, PollQuery};
use stonefly_agent_core::health::{Health, Readiness};
use stonefly_agent_core::link::Link;
use stonefly_agent_core::supervisor::{
    Event, Fence, ProbeTestLauncher, SessionFactory, Supervisor, supervise,
};
use stonefly_application::ports::Clock;
use stonefly_protocol::{
    Assignment, AssignmentsResponse, BatchReceipt, Capabilities, DeregisterRequest,
    ObservationBatch, ProbeSettings, ProbeTestJob, ProbeTestResult, RegisterRequest,
    RegisterResponse, RenditionSelection, Sampling, Source,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// The wall clock of paused tokio time: 2027-01-15T08:00:00Z plus the time slept.
#[derive(Debug)]
struct PausedClock {
    start: tokio::time::Instant,
}

impl Clock for PausedClock {
    fn now(&self) -> Timestamp {
        let elapsed = SignedDuration::try_from(self.start.elapsed()).unwrap();
        Timestamp::constant(1_800_000_000, 0)
            .checked_add(elapsed)
            .unwrap()
    }
}

/// Answers polls from a script, one answer per poll, then holds the next poll until the test
/// ends. Records every query. Its clock runs 2 s behind the agent's.
struct ScriptedPlane {
    clock: PausedClock,
    answers: Mutex<VecDeque<Result<AssignmentsResponse, ControlError>>>,
    queries: Mutex<Vec<PollQuery>>,
    registrations: Mutex<u32>,
}

impl ScriptedPlane {
    fn server_time(&self) -> Timestamp {
        self.clock
            .now()
            .checked_sub(SignedDuration::from_secs(2))
            .unwrap()
    }
}

#[async_trait]
impl ControlPlane for ScriptedPlane {
    async fn register(&self, _request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        // The server mints a new id at each registration: 0xa1, 0xa2, ...
        let mut registrations = self.registrations.lock().unwrap();
        *registrations += 1;
        Ok(RegisterResponse {
            agent_id: Uuid::from_u128(0xa0 + u128::from(*registrations)),
            region: "home".to_owned(),
            protocol_version: 1,
            server_time: self.server_time(),
            liveness_timeout: SignedDuration::from_secs(15),
        })
    }

    async fn assignments(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        self.queries.lock().unwrap().push(query.clone());
        // Each answer arrives a second after the poll, as a held poll would.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let next = self.answers.lock().unwrap().pop_front();
        match next {
            Some(Ok(mut answer)) => {
                answer.server_time = self.server_time();
                Ok(answer)
            }
            Some(Err(error)) => Err(error),
            None => std::future::pending().await,
        }
    }

    async fn observations(&self, _batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        Ok(BatchReceipt::default())
    }

    async fn deregister(&self, _request: &DeregisterRequest) -> Result<(), ControlError> {
        Ok(())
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

/// What the factory saw, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Started(u128, i64, String),
    Stopped(u128, i64),
}

#[derive(Default)]
struct RecordingFactory {
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl SessionFactory for RecordingFactory {
    fn start(&self, assignment: Assignment, stop: CancellationToken) -> JoinHandle<()> {
        let id = assignment.endpoint_id.as_u128();
        let generation = assignment.generation;
        self.seen
            .lock()
            .unwrap()
            .push(Seen::Started(id, generation, assignment.config_version));
        let seen = self.seen.clone();
        tokio::spawn(async move {
            stop.cancelled().await;
            seen.lock().unwrap().push(Seen::Stopped(id, generation));
        })
    }
}

#[derive(Default)]
struct RecordingTests(Mutex<Vec<Uuid>>);

impl ProbeTestLauncher for RecordingTests {
    fn launch(&self, job: ProbeTestJob) {
        self.0.lock().unwrap().push(job.id);
    }
}

fn assignment(endpoint: u128, generation: i64, config: &str) -> Assignment {
    Assignment {
        endpoint_id: Uuid::from_u128(endpoint),
        channel_id: Uuid::from_u128(0xc0),
        generation,
        config_version: config.to_owned(),
        format: "hls".to_owned(),
        source: Source::Static {
            url: "https://cdn.example.com/live/master.m3u8".to_owned(),
        },
        credential: None,
        allowed_hosts: Vec::new(),
        probe: ProbeSettings {
            profile: "standard".to_owned(),
            renditions: RenditionSelection::All,
            sampling: Sampling::EachRenditionEvery {
                every: SignedDuration::from_mins(1),
            },
        },
    }
}

fn answer(
    version: &str,
    set: Option<Vec<Assignment>>,
) -> Result<AssignmentsResponse, ControlError> {
    Ok(AssignmentsResponse {
        version: version.to_owned(),
        // Set by the plane as it answers.
        server_time: Timestamp::constant(0, 0),
        assignments: set,
        probe_tests: Vec::new(),
    })
}

struct Rig {
    plane: Arc<ScriptedPlane>,
    seen: Arc<Mutex<Vec<Seen>>>,
    tests: Arc<RecordingTests>,
    events: mpsc::UnboundedSender<Event>,
    health: Health,
    stop: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

impl Rig {
    async fn start(script: Vec<Result<AssignmentsResponse, ControlError>>) -> Self {
        let start = tokio::time::Instant::now();
        let plane = Arc::new(ScriptedPlane {
            clock: PausedClock { start },
            answers: Mutex::new(script.into()),
            queries: Mutex::new(Vec::new()),
            registrations: Mutex::new(0),
        });
        let clock = Arc::new(PausedClock { start });
        let link = Arc::new(Link::new(
            plane.clone(),
            clock,
            RegisterRequest {
                name: "agent-1".to_owned(),
                agent_version: "0.1.0".to_owned(),
                protocol_version: 1,
                capabilities: Capabilities::default(),
            },
            ClockOffset::default(),
        ));
        let factory = RecordingFactory::default();
        let seen = factory.seen.clone();
        let tests = Arc::new(RecordingTests::default());
        let health = Health::default();
        let stop = CancellationToken::new();
        assert!(register(&link, &health, &stop).await);
        let (events, receive) = mpsc::unbounded_channel();
        let supervisor = Supervisor::new(Arc::new(factory), tests.clone());
        let tasks = vec![
            tokio::spawn(supervise(supervisor, receive, stop.clone())),
            tokio::spawn(poll_assignments(
                link,
                events.clone(),
                health.clone(),
                stop.clone(),
            )),
        ];
        Self {
            plane,
            seen,
            tests,
            events,
            health,
            stop,
            tasks,
        }
    }

    /// What happened since the last look, sorted: a stopped session records its stop as it
    /// ends, after the next one of its endpoint may have started.
    fn take_seen(&self) -> Vec<Seen> {
        let mut seen = std::mem::take(&mut *self.seen.lock().unwrap());
        seen.sort_by_key(|seen| format!("{seen:?}"));
        seen
    }

    async fn finish(self) -> Vec<Seen> {
        self.stop.cancel();
        let seen = self.seen.clone();
        for task in self.tasks {
            task.await.unwrap();
        }
        seen.lock().unwrap().clone()
    }
}

/// Lets every poll in the script be answered and acted on.
async fn settle(seconds: u64) {
    tokio::time::sleep(Duration::from_millis(seconds * 1000 + 100)).await;
}

#[tokio::test(start_paused = true)]
async fn sessions_start_stop_and_restart_as_the_set_changes() {
    let rig = Rig::start(vec![
        answer(
            "v1",
            Some(vec![assignment(1, 1, "a"), assignment(2, 1, "a")]),
        ),
        // Unchanged: no set, nothing to do.
        answer("v1", None),
        // Endpoint 1's configuration changed, 2 left, 3 arrived.
        answer(
            "v2",
            Some(vec![assignment(1, 1, "b"), assignment(3, 1, "a")]),
        ),
        // Endpoint 1 moved away and back: a new generation, same configuration.
        answer(
            "v3",
            Some(vec![assignment(1, 2, "b"), assignment(3, 1, "a")]),
        ),
    ])
    .await;

    settle(1).await;
    assert_eq!(
        rig.take_seen(),
        [
            Seen::Started(1, 1, "a".to_owned()),
            Seen::Started(2, 1, "a".to_owned())
        ]
    );
    assert_eq!(rig.health.readiness(), Readiness::Ready);

    settle(1).await;
    assert_eq!(rig.take_seen(), [], "an unchanged set changes nothing");

    settle(1).await;
    let changes = rig.take_seen();
    for expected in [
        Seen::Stopped(1, 1),
        Seen::Started(1, 1, "b".to_owned()),
        Seen::Stopped(2, 1),
        Seen::Started(3, 1, "a".to_owned()),
    ] {
        assert!(
            changes.contains(&expected),
            "{expected:?} missing: {changes:?}"
        );
    }
    assert_eq!(changes.len(), 4, "{changes:?}");

    settle(1).await;
    assert_eq!(
        rig.take_seen(),
        [Seen::Started(1, 2, "b".to_owned()), Seen::Stopped(1, 1)]
    );

    // Each poll sent back the version it held, and the clock offset once measured.
    let queries = rig.plane.queries.lock().unwrap().clone();
    let versions: Vec<Option<&str>> = queries.iter().map(|q| q.version.as_deref()).collect();
    assert_eq!(
        &versions[..5],
        [None, Some("v1"), Some("v1"), Some("v2"), Some("v3")]
    );
    assert!(queries.iter().all(|q| q.agent_id == Uuid::from_u128(0xa1)));
    // The server's clock runs 2 s behind: an offset of +2 s, measured from the first answer on.
    assert_eq!(queries[1].clock_offset_ms, Some(2_000));

    let mut left = rig.finish().await;
    left.sort_by_key(|seen| format!("{seen:?}"));
    assert_eq!(left, [Seen::Stopped(1, 2), Seen::Stopped(3, 1)]);
}

#[tokio::test(start_paused = true)]
async fn an_empty_set_stops_every_session() {
    let rig = Rig::start(vec![
        answer("v1", Some(vec![assignment(1, 1, "a")])),
        answer("v2", Some(Vec::new())),
    ])
    .await;
    settle(2).await;
    assert_eq!(
        rig.take_seen(),
        [Seen::Started(1, 1, "a".to_owned()), Seen::Stopped(1, 1)]
    );
    assert_eq!(rig.finish().await, []);
}

#[tokio::test(start_paused = true)]
async fn a_fenced_session_stops_unless_it_holds_the_current_generation() {
    let rig = Rig::start(vec![answer(
        "v1",
        Some(vec![
            assignment(1, 4, "a"),
            assignment(2, 1, "a"),
            assignment(3, 2, "a"),
        ]),
    )])
    .await;
    settle(1).await;
    rig.take_seen();

    // Endpoint 2's report came from an older session: the one running holds generation 1, the
    // current one, and keeps going.
    rig.events
        .send(Event::Fenced(Fence {
            endpoint_id: Uuid::from_u128(2),
            refused: 0,
            current_generation: Some(1),
        }))
        .unwrap();
    // Endpoint 1 moved on to generation 5: its session stops, and is not restarted until the
    // set says so.
    rig.events
        .send(Event::Fenced(Fence {
            endpoint_id: Uuid::from_u128(1),
            refused: 4,
            current_generation: Some(5),
        }))
        .unwrap();
    settle(0).await;
    assert_eq!(rig.take_seen(), [Seen::Stopped(1, 4)]);

    // Assigned to nobody: stops too.
    rig.events
        .send(Event::Fenced(Fence {
            endpoint_id: Uuid::from_u128(2),
            refused: 1,
            current_generation: None,
        }))
        .unwrap();
    settle(0).await;
    assert_eq!(rig.take_seen(), [Seen::Stopped(2, 1)]);

    // Refused at the generation still current: another agent id holds it, a registration of
    // this process the server forgot. The session belongs to that registration and stops.
    rig.events
        .send(Event::Fenced(Fence {
            endpoint_id: Uuid::from_u128(3),
            refused: 2,
            current_generation: Some(2),
        }))
        .unwrap();
    settle(0).await;
    assert_eq!(rig.take_seen(), [Seen::Stopped(3, 2)]);
    assert_eq!(rig.finish().await, []);
}

#[tokio::test(start_paused = true)]
async fn an_agent_the_server_forgot_registers_again_and_asks_for_the_whole_set() {
    let rig = Rig::start(vec![
        answer("v1", Some(vec![assignment(1, 1, "a")])),
        Err(ControlError::UnknownAgent),
        answer("v2", Some(vec![assignment(1, 2, "a")])),
    ])
    .await;
    settle(3).await;
    assert_eq!(*rig.plane.registrations.lock().unwrap(), 2);
    let queries = rig.plane.queries.lock().unwrap().clone();
    let versions: Vec<Option<&str>> = queries.iter().map(|q| q.version.as_deref()).collect();
    assert_eq!(&versions[..3], [None, Some("v1"), None]);
    assert_eq!(
        rig.take_seen(),
        [
            Seen::Started(1, 1, "a".to_owned()),
            Seen::Started(1, 2, "a".to_owned()),
            Seen::Stopped(1, 1),
        ]
    );
    rig.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_poll_is_retried_within_seconds_and_probe_tests_are_launched() {
    let test = Uuid::from_u128(0x7e57);
    let mut with_test = answer("v1", Some(Vec::new())).unwrap();
    with_test.probe_tests = vec![ProbeTestJob {
        id: test,
        format: "hls".to_owned(),
        source: Source::Static {
            url: "https://cdn.example.com/live/master.m3u8".to_owned(),
        },
        credential: None,
        allowed_hosts: Vec::new(),
        deadline: Timestamp::constant(1_800_000_060, 0),
    }];
    let rig = Rig::start(vec![
        Err(ControlError::Unavailable("connection refused".to_owned())),
        Ok(with_test),
    ])
    .await;
    // The failed poll (1 s) waits at most 1 s before the next one, answered 1 s later.
    settle(3).await;
    assert_eq!(*rig.tests.0.lock().unwrap(), [test]);
    assert_eq!(rig.plane.queries.lock().unwrap().len(), 3);
    assert_eq!(rig.health.readiness(), Readiness::Ready);
    rig.finish().await;
}

/// Sessions that never end, whatever their stop token says: a bug, or a read that ignores it.
struct Stuck;

impl SessionFactory for Stuck {
    fn start(&self, _assignment: Assignment, _stop: CancellationToken) -> JoinHandle<()> {
        tokio::spawn(std::future::pending())
    }
}

#[tokio::test(start_paused = true)]
async fn stopping_waits_for_every_session_together_not_each_in_turn() {
    let mut supervisor = Supervisor::new(Arc::new(Stuck), Arc::new(RecordingTests::default()));
    supervisor.apply(
        (1..=3)
            .map(|endpoint| assignment(endpoint, 1, "1"))
            .collect(),
    );
    let started = tokio::time::Instant::now();
    // Paused time: a stop that waited 5 s for each session would take 15 s here.
    supervisor.stop_all().await;
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert!(supervisor.running().is_empty());
}
