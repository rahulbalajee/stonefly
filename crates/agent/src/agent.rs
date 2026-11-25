//! The whole agent: registration, the assignments long poll, the supervisor with its probe
//! sessions and probe tests, and the uploader, wired together and stopped in order.
//!
//! The binary adds its configuration, the real fetcher and control-plane client, and the
//! operations port; tests run the same wiring in process against fakes.

use std::sync::Arc;
use std::time::Duration;

use stonefly_application::ports::Clock;
use stonefly_protocol::{PROTOCOL_VERSION, RegisterRequest};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::assignments::{poll_assignments, register};
use crate::clock::ClockOffset;
use crate::control::ControlPlane;
use crate::health::Health;
use crate::http::{Http, PLAYLIST_FETCHES_PER_AGENT, PlaylistSlots};
use crate::link::Link;
use crate::probe_test::ProbeTests;
use crate::registry::Registries;
use crate::session::{ProbeSessions, SessionSettings};
use crate::sink::ObservationSink;
use crate::supervisor::{Supervisor, supervise};
use crate::uploader::{UploadStats, Uploader, UploaderSettings};

/// Everything an agent is made of.
pub struct AgentParts {
    /// Chosen at start, so a restarted process is a new agent (ADR 0013).
    pub agent_id: Uuid,
    /// For people: the pod or host name.
    pub name: String,
    pub plane: Arc<dyn ControlPlane>,
    pub http: Arc<dyn Http>,
    pub clock: Arc<dyn Clock>,
    pub registries: Arc<Registries>,
    pub settings: AgentSettings,
}

impl std::fmt::Debug for AgentParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentParts")
            .field("agent_id", &self.agent_id)
            .field("name", &self.name)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentSettings {
    pub sessions: SessionSettings,
    pub uploader: UploaderSettings,
    /// Probe tests running at once.
    pub probe_tests_at_once: usize,
    /// Playlist fetches the whole agent runs at once, sessions and probe tests together
    /// ([`PLAYLIST_FETCHES_PER_AGENT`]).
    pub playlist_fetches_at_once: usize,
    /// Observations waiting between the sessions and the uploader. The uploader takes them as
    /// they come; this only absorbs a burst while it is busy, and past it they are dropped and
    /// counted.
    pub queue: usize,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            sessions: SessionSettings::default(),
            uploader: UploaderSettings::default(),
            probe_tests_at_once: 4,
            playlist_fetches_at_once: PLAYLIST_FETCHES_PER_AGENT,
            queue: 10_000,
        }
    }
}

/// A random agent id (version 4). A restarted process registers as a new agent.
pub fn new_agent_id() -> Uuid {
    let mut bytes = [0_u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // No system randomness: a time-ordered id is still unique to this start.
        return Uuid::now_v7();
    }
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// A running agent.
#[derive(Debug)]
pub struct Agent {
    agent_id: Uuid,
    health: Health,
    uploader: Uploader,
    stop: CancellationToken,
    upload_stop: CancellationToken,
    work: JoinHandle<()>,
    upload: JoinHandle<()>,
    drain_for: Duration,
}

impl Agent {
    /// Starts the agent: it registers, then polls and probes until stopped.
    pub fn start(parts: AgentParts) -> Self {
        let health = Health::default();
        let link = Arc::new(Link::new(
            parts.plane,
            parts.clock.clone(),
            RegisterRequest {
                agent_id: parts.agent_id,
                name: parts.name,
                agent_version: env!("CARGO_PKG_VERSION").to_owned(),
                protocol_version: PROTOCOL_VERSION,
                capabilities: parts.registries.capabilities(),
            },
            ClockOffset::default(),
        ));
        let settings = parts.settings;
        let (sink, observations) = ObservationSink::channel(settings.queue);
        let (events, events_received) = mpsc::unbounded_channel();
        let slots = PlaylistSlots::new(settings.playlist_fetches_at_once);
        let sessions = ProbeSessions::new(
            parts.registries.clone(),
            parts.http.clone(),
            parts.clock.clone(),
            sink,
            settings.sessions,
        )
        .sharing(slots.clone());
        let tests = ProbeTests::new(
            parts.registries,
            parts.http,
            parts.clock,
            link.clone(),
            settings.probe_tests_at_once,
        )
        .max_renditions(settings.sessions.max_renditions)
        .sharing(slots);
        let supervisor = Supervisor::new(Arc::new(sessions), Arc::new(tests));
        let uploader = Uploader::new(link.clone(), events.clone(), settings.uploader);

        let stop = CancellationToken::new();
        let upload_stop = CancellationToken::new();
        // The uploader ends when every session has gone (its queue closes) and then sends
        // what it holds; `upload_stop` only cuts that short.
        let upload = tokio::spawn(uploader.clone().run(observations, upload_stop.clone()));
        let work = tokio::spawn({
            let health = health.clone();
            let stop = stop.clone();
            async move {
                let supervising =
                    tokio::spawn(supervise(supervisor, events_received, stop.clone()));
                if register(&link, &health, &stop).await {
                    poll_assignments(link, events, health, stop.clone()).await;
                }
                // Polling ends only when stopping; the supervisor then stops every session.
                stop.cancel();
                let _ = supervising.await;
            }
        });
        Self {
            agent_id: parts.agent_id,
            health,
            uploader,
            stop,
            upload_stop,
            work,
            upload,
            drain_for: settings.uploader.drain_for,
        }
    }

    pub fn agent_id(&self) -> Uuid {
        self.agent_id
    }

    /// What `/readyz` answers.
    pub fn health(&self) -> Health {
        self.health.clone()
    }

    pub fn upload_stats(&self) -> UploadStats {
        self.uploader.stats()
    }

    /// Stops in order: not ready, no more polls, sessions stopped, then what is buffered sent
    /// for a few seconds. Returns once everything has ended.
    pub async fn stop(self) {
        self.health.stopping();
        self.stop.cancel();
        let _ = self.work.await;
        let mut upload = self.upload;
        // The uploader drains for `drain_for` once its queue closes; a little more, then cut.
        if tokio::time::timeout(self.drain_for + Duration::from_secs(1), &mut upload)
            .await
            .is_err()
        {
            self.upload_stop.cancel();
            let _ = upload.await;
        }
        tracing::info!(agent_id = %self.agent_id, "the agent stopped");
    }
}
