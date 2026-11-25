//! One probe session per assignment.
//!
//! The supervisor holds the running sessions by endpoint and reconciles them with each set the
//! assignments long poll hands it: a session starts for a new endpoint, stops for one that
//! left, and restarts when its generation or configuration changed (a session holds the state
//! of one assignment, ADR 0004, and every report carries its generation). Ingestion fences a
//! session that lost its assignment (409 `stale_generation`, ADR 0013); the uploader passes
//! that on and the session stops at once, without waiting for the next poll.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use stonefly_protocol::{Assignment, FencedEndpoint, ProbeTestJob};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How long a stopping agent waits for its sessions to end.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// What the supervisor acts on.
#[derive(Debug)]
pub enum Event {
    /// The whole set of the agent's assignments, as the long poll answered it.
    Assignments(Vec<Assignment>),
    /// Probe tests to run now.
    ProbeTests(Vec<ProbeTestJob>),
    /// Ingestion refused a session's report: the endpoint has moved on.
    Fenced(FencedEndpoint),
}

/// Starts the session of one assignment. It runs until `stop` is cancelled.
pub trait SessionFactory: Send + Sync {
    fn start(&self, assignment: Assignment, stop: CancellationToken) -> JoinHandle<()>;
}

/// Runs a probe test in the background.
pub trait ProbeTestLauncher: Send + Sync {
    fn launch(&self, job: ProbeTestJob);
}

struct Running {
    generation: i64,
    config_version: String,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

pub struct Supervisor {
    sessions: Arc<dyn SessionFactory>,
    probe_tests: Arc<dyn ProbeTestLauncher>,
    running: HashMap<Uuid, Running>,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("running", &self.running())
            .finish_non_exhaustive()
    }
}

impl Supervisor {
    pub fn new(sessions: Arc<dyn SessionFactory>, probe_tests: Arc<dyn ProbeTestLauncher>) -> Self {
        Self {
            sessions,
            probe_tests,
            running: HashMap::new(),
        }
    }

    /// The running sessions: endpoint and generation.
    pub fn running(&self) -> BTreeMap<Uuid, i64> {
        self.running
            .iter()
            .map(|(endpoint, running)| (*endpoint, running.generation))
            .collect()
    }

    pub fn handle(&mut self, event: Event) {
        match event {
            Event::Assignments(set) => self.apply(set),
            Event::ProbeTests(jobs) => {
                for job in jobs {
                    self.probe_tests.launch(job);
                }
            }
            Event::Fenced(fenced) => self.fence(&fenced),
        }
    }

    /// Reconciles the running sessions with a new set.
    pub fn apply(&mut self, set: Vec<Assignment>) {
        let mut wanted: HashMap<Uuid, Assignment> = HashMap::with_capacity(set.len());
        for assignment in set {
            wanted.insert(assignment.endpoint_id, assignment);
        }
        let gone: Vec<Uuid> = self
            .running
            .keys()
            .filter(|endpoint| !wanted.contains_key(endpoint))
            .copied()
            .collect();
        for endpoint in gone {
            self.stop(endpoint, "unassigned");
        }
        for (endpoint, assignment) in wanted {
            match self.running.get(&endpoint) {
                Some(running)
                    if running.generation == assignment.generation
                        && running.config_version == assignment.config_version => {}
                Some(running) => {
                    let reason = if running.generation == assignment.generation {
                        "reconfigured"
                    } else {
                        "new_generation"
                    };
                    self.stop(endpoint, reason);
                    self.start(assignment);
                }
                None => self.start(assignment),
            }
        }
        metrics::gauge!("stonefly_agent_sessions").set(self.running.len() as f64);
    }

    /// Stops the endpoint's session unless it holds the generation now current.
    pub fn fence(&mut self, fenced: &FencedEndpoint) {
        let Some(running) = self.running.get(&fenced.endpoint_id) else {
            return;
        };
        if Some(running.generation) == fenced.current_generation {
            return;
        }
        tracing::warn!(
            endpoint_id = %fenced.endpoint_id,
            generation = running.generation,
            current_generation = fenced.current_generation,
            "the endpoint has moved on: stopping its session"
        );
        self.stop(fenced.endpoint_id, "fenced");
        metrics::gauge!("stonefly_agent_sessions").set(self.running.len() as f64);
    }

    fn start(&mut self, assignment: Assignment) {
        let endpoint = assignment.endpoint_id;
        let generation = assignment.generation;
        let config_version = assignment.config_version.clone();
        tracing::info!(
            endpoint_id = %endpoint,
            generation,
            profile = assignment.probe.profile,
            "starting the probe session"
        );
        let stop = CancellationToken::new();
        let task = self.sessions.start(assignment, stop.clone());
        metrics::counter!("stonefly_agent_sessions_started_total").increment(1);
        self.running.insert(
            endpoint,
            Running {
                generation,
                config_version,
                stop,
                task,
            },
        );
    }

    /// Cancels the session. It ends at its next step; nothing waits for it here, so the next
    /// session of the endpoint starts at once.
    fn stop(&mut self, endpoint: Uuid, reason: &'static str) {
        if let Some(running) = self.running.remove(&endpoint) {
            tracing::info!(
                endpoint_id = %endpoint,
                generation = running.generation,
                reason,
                "stopping the probe session"
            );
            running.stop.cancel();
            metrics::counter!("stonefly_agent_sessions_stopped_total", "reason" => reason)
                .increment(1);
        }
    }

    /// Stops every session and waits for them all together, up to a few seconds: one deadline
    /// for all, not a wait per session in turn, which would let a few stuck sessions use up
    /// the agent's whole shutdown grace before the uploader sends what it holds.
    pub async fn stop_all(&mut self) {
        let stopping: Vec<Running> = self.running.drain().map(|(_, running)| running).collect();
        for running in &stopping {
            running.stop.cancel();
        }
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        for running in stopping {
            let _ = tokio::time::timeout_at(deadline, running.task).await;
        }
    }
}

/// Acts on events until `stop` is cancelled or every sender has gone, then stops every session.
pub async fn supervise(
    mut supervisor: Supervisor,
    mut events: mpsc::UnboundedReceiver<Event>,
    stop: CancellationToken,
) {
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            event = events.recv() => match event {
                Some(event) => supervisor.handle(event),
                None => break,
            },
        }
    }
    supervisor.stop_all().await;
}
