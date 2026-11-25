//! The whole agent: registration, the assignments long poll, the supervisor with its probe
//! sessions and probe tests, and the uploader, wired together and stopped in order. A graceful
//! stop ends with a deregistration, after the last batch was sent, so the agent's endpoints
//! move to other agents at the engine's next pass (ADR 0013).
//!
//! The binary adds its configuration, the real fetcher and control-plane client, and the
//! operations port; tests run the same wiring in process against fakes.

use std::sync::Arc;
use std::time::Duration;

use stonefly_application::ports::Clock;
use stonefly_protocol::{PROTOCOL_VERSION, RegisterRequest};
use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::assignments::{poll_assignments, register};
use crate::backoff::Backoff;
use crate::clock::ClockOffset;
use crate::control::{ControlError, ControlPlane};
use crate::health::{Health, Liveness};
use crate::http::{Http, PLAYLIST_FETCHES_PER_AGENT, PlaylistSlots};
use crate::link::Link;
use crate::probe_test::ProbeTests;
use crate::registry::Registries;
use crate::session::{ProbeSessions, SessionSettings};
use crate::sink::ObservationSink;
use crate::supervisor::{Supervisor, supervise};
use crate::uploader::{UploadStats, Uploader, UploaderSettings};

/// Everything an agent is made of. The agent's id is not one of them: the server mints it at
/// registration, so a restarted process is a new agent (ADR 0013).
pub struct AgentParts {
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
    /// How long an assignments poll may take; `None` derives it from the liveness timeout the
    /// server states at registration ([`crate::link::poll_timeout_for`]).
    pub poll_timeout: Option<Duration>,
    /// How long a stop may take, from the moment it begins: deregistration retries end with
    /// it (`STONEFLY_AGENT_SHUTDOWN_GRACE`).
    pub shutdown_grace: Duration,
}

/// The most a stopping agent spends deregistering, within its shutdown grace: a few quick
/// retries of a 5xx or a lost connection. Past it the server moves the endpoints one liveness
/// timeout after the agent's last request anyway.
pub const DEREGISTER_FOR: Duration = Duration::from_secs(3);

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            sessions: SessionSettings::default(),
            uploader: UploaderSettings::default(),
            probe_tests_at_once: 4,
            playlist_fetches_at_once: PLAYLIST_FETCHES_PER_AGENT,
            queue: 10_000,
            poll_timeout: None,
            shutdown_grace: Duration::from_secs(10),
        }
    }
}

/// A running agent.
#[derive(Debug)]
pub struct Agent {
    link: Arc<Link>,
    shutdown_grace: Duration,
    health: Health,
    uploader: Uploader,
    stop: CancellationToken,
    /// Cancelled when a part the agent cannot work without has ended outside shutdown.
    failed: CancellationToken,
    /// Watches the parts and stops them in order; answers why the agent failed, if it did.
    core: JoinHandle<Option<String>>,
}

impl Agent {
    /// Starts the agent: it registers, then polls and probes until stopped.
    pub fn start(parts: AgentParts) -> Self {
        let health = Health::default();
        let offset = ClockOffset::default();
        let link = Arc::new(
            Link::new(
                parts.plane,
                parts.clock.clone(),
                RegisterRequest {
                    name: parts.name,
                    agent_version: env!("CARGO_PKG_VERSION").to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    capabilities: parts.registries.capabilities(),
                },
                offset.clone(),
            )
            .with_poll_timeout(parts.settings.poll_timeout),
        );
        let link_for_agent = link.clone();
        let settings = parts.settings;
        let (sink, observations) = ObservationSink::channel(settings.queue);
        // Each observation carries the offset measured when it was made (ADR 0013).
        let sink = sink.stamping(offset);
        let (events, events_received) = mpsc::unbounded_channel();
        let uploader =
            Uploader::new(link.clone(), events.clone(), settings.uploader).counting_drops_of(&sink);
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

        let stop = CancellationToken::new();
        let failed = CancellationToken::new();
        let upload_stop = CancellationToken::new();
        // The uploader ends when every session has gone (its queue closes) and then sends
        // what it holds; `upload_stop` only cuts that short.
        let upload = tokio::spawn(uploader.clone().run(observations, upload_stop.clone()));
        let supervising = tokio::spawn(supervise(supervisor, events_received, stop.clone()));
        let polling = tokio::spawn({
            let health = health.clone();
            let stop = stop.clone();
            async move {
                if register(&link, &health, &stop).await {
                    poll_assignments(link, events, health, stop).await;
                }
            }
        });
        let core = tokio::spawn(watch(
            Core {
                polling: Some(polling),
                supervising: Some(supervising),
                upload: Some(upload),
            },
            Watch {
                stop: stop.clone(),
                upload_stop,
                failed: failed.clone(),
                health: health.clone(),
                drain_for: settings.uploader.drain_for,
            },
        ));
        Self {
            link: link_for_agent,
            shutdown_grace: settings.shutdown_grace,
            health,
            uploader,
            stop,
            failed,
            core,
        }
    }

    /// The id the server minted at the latest registration; `None` before the first.
    pub fn agent_id(&self) -> Option<Uuid> {
        self.link.agent_id()
    }

    /// Resolves when a part the agent cannot work without (the assignments poll, the
    /// supervisor, the uploader) has ended while the agent was not stopping, with why.
    pub async fn failed(&self) -> String {
        self.failed.cancelled().await;
        match self.health.liveness() {
            Liveness::Broken(why) => why,
            // The watcher marks the agent broken before it cancels the token.
            Liveness::Alive => "a part of the agent ended".to_owned(),
        }
    }

    /// What `/readyz` answers.
    pub fn health(&self) -> Health {
        self.health.clone()
    }

    pub fn upload_stats(&self) -> UploadStats {
        self.uploader.stats()
    }

    /// Stops in order: not ready, no more polls, sessions stopped, what is buffered sent for a
    /// few seconds, then deregistered, so the endpoints move to other agents at once. Returns
    /// once everything has ended, with why the agent failed when a part of it had ended before
    /// (the process must then exit as failed); a failed agent deregisters too, as its
    /// replacement is a new agent anyway.
    pub async fn stop(self) -> Option<String> {
        let until = tokio::time::Instant::now() + self.shutdown_grace;
        self.health.stopping();
        self.stop.cancel();
        let failure = match self.core.await {
            Ok(failure) => failure,
            Err(error) => Some(format!("watching the agent failed: {error}")),
        };
        // Only now: from the server's answer on, every request of this agent is refused as
        // unknown, so a batch still to send would be lost.
        deregister(
            &self.link,
            until.min(tokio::time::Instant::now() + DEREGISTER_FOR),
        )
        .await;
        tracing::info!(agent_id = ?self.link.agent_id(), "the agent stopped");
        failure
    }
}

/// Deregisters, retrying a 5xx or a lost connection until `until`. Done at a 204, and at
/// `unknown_agent` or 401 too: the server no longer counts the agent live, so nothing is left
/// to hand over. Giving up costs only time: the endpoints move one liveness timeout after the
/// agent's last request.
async fn deregister(link: &Link, until: tokio::time::Instant) {
    let mut backoff = Backoff::new(Duration::from_millis(200), Duration::from_secs(1));
    loop {
        let error = match tokio::time::timeout_at(until, link.deregister()).await {
            Ok(Ok(None)) => return,
            Ok(Ok(Some(agent_id))) => {
                tracing::info!(
                    %agent_id,
                    "deregistered: the agent's endpoints move to other agents at the engine's \
                     next pass"
                );
                metrics::counter!("stonefly_agent_deregistrations_total", "outcome" => "done")
                    .increment(1);
                return;
            }
            Ok(Err(error)) => error,
            Err(_) => ControlError::Unavailable("no answer within the shutdown grace".to_owned()),
        };
        let retry = match &error {
            ControlError::UnknownAgent | ControlError::Unauthenticated => {
                tracing::info!(%error, "nothing to deregister: the server no longer counts this agent live");
                metrics::counter!("stonefly_agent_deregistrations_total", "outcome" => "gone")
                    .increment(1);
                return;
            }
            ControlError::Unavailable(_) => true,
            ControlError::TooManyAgents(_)
            | ControlError::StaleGeneration(_)
            | ControlError::TooLarge(_)
            | ControlError::Refused { .. } => false,
        };
        let wait = backoff.next_wait();
        if !retry || tokio::time::Instant::now() + wait >= until {
            tracing::warn!(
                %error,
                "could not deregister: the agent's endpoints move one liveness timeout after \
                 its last request"
            );
            metrics::counter!("stonefly_agent_deregistrations_total", "outcome" => "failed")
                .increment(1);
            return;
        }
        tokio::time::sleep(wait).await;
    }
}

/// The parts the agent cannot work without, each `None` once it has ended.
struct Core {
    polling: Option<JoinHandle<()>>,
    supervising: Option<JoinHandle<()>>,
    upload: Option<JoinHandle<()>>,
}

struct Watch {
    stop: CancellationToken,
    upload_stop: CancellationToken,
    failed: CancellationToken,
    health: Health,
    drain_for: Duration,
}

/// Waits for the agent to stop, or for one of its parts to end first: without the assignments
/// poll it probes stale assignments forever, without the supervisor it stops probing, and
/// without the uploader every report is dropped while it still polls, so its endpoints stay on
/// it and go unknown, all while it looks healthy. A part ending outside shutdown marks the
/// agent broken (`/livez` fails) and stops the rest. Then stops in order: polls, sessions, and
/// the uploader after it has sent what it holds. Returns why it failed, if it did.
async fn watch(mut core: Core, watch: Watch) -> Option<String> {
    let failure = tokio::select! {
        biased;
        () = watch.stop.cancelled() => None,
        ended = finished(&mut core.polling) => Some(why("the assignments poll", &ended)),
        ended = finished(&mut core.supervising) => Some(why("the supervisor", &ended)),
        ended = finished(&mut core.upload) => Some(why("the uploader", &ended)),
    };
    if let Some(why) = &failure {
        tracing::error!(reason = %why, "a part of the agent ended: stopping, to be restarted");
        metrics::counter!("stonefly_agent_failures_total").increment(1);
        watch.health.broken(why.clone());
        watch.failed.cancel();
    }
    watch.stop.cancel();
    if let Some(polling) = core.polling.take() {
        let _ = polling.await;
    }
    // The supervisor stops every session, which closes the uploader's queue.
    if let Some(supervising) = core.supervising.take() {
        let _ = supervising.await;
    }
    if let Some(mut upload) = core.upload.take() {
        // The uploader drains for `drain_for` once its queue closes; a little more, then cut.
        if tokio::time::timeout(watch.drain_for + Duration::from_secs(1), &mut upload)
            .await
            .is_err()
        {
            watch.upload_stop.cancel();
            let _ = upload.await;
        }
    }
    failure
}

/// Waits for a part to end; never, once it has.
async fn finished(part: &mut Option<JoinHandle<()>>) -> Result<(), JoinError> {
    let Some(running) = part.as_mut() else {
        return std::future::pending().await;
    };
    let ended = running.await;
    *part = None;
    ended
}

fn why(part: &str, ended: &Result<(), JoinError>) -> String {
    match ended {
        Ok(()) => format!("{part} ended"),
        Err(error) if error.is_panic() => format!("{part} panicked"),
        Err(_) => format!("{part} was cancelled"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, reason = "tests")]

    use super::*;

    fn watching() -> (Watch, CancellationToken, Health) {
        let stop = CancellationToken::new();
        let health = Health::default();
        (
            Watch {
                stop: stop.clone(),
                upload_stop: CancellationToken::new(),
                failed: CancellationToken::new(),
                health: health.clone(),
                drain_for: Duration::from_secs(5),
            },
            stop,
            health,
        )
    }

    /// A part that runs until the agent stops.
    fn until(stop: &CancellationToken) -> Option<JoinHandle<()>> {
        let stop = stop.clone();
        Some(tokio::spawn(async move { stop.cancelled().await }))
    }

    #[tokio::test(start_paused = true)]
    async fn the_supervisor_or_the_uploader_ending_early_fails_the_agent() {
        for (which, expected) in [
            (1, "the supervisor panicked"),
            (2, "the uploader ended"),
            (0, "the assignments poll ended"),
        ] {
            let (watch_with, stop, health) = watching();
            let failed = watch_with.failed.clone();
            let ended: Option<JoinHandle<()>> = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if which == 1 {
                    panic!("a bug in the supervisor");
                }
            }));
            let mut parts = [until(&stop), until(&stop), until(&stop)];
            parts[which] = ended;
            let [polling, supervising, upload] = parts;
            let watching = watch(
                Core {
                    polling,
                    supervising,
                    upload,
                },
                watch_with,
            );
            // Paused time: a watcher that never notices fails here at once.
            let failure = tokio::time::timeout(Duration::from_secs(60), watching).await;
            assert_eq!(failure.ok().flatten().as_deref(), Some(expected));
            assert!(failed.is_cancelled());
            assert!(stop.is_cancelled(), "the rest is stopped");
            assert_eq!(health.liveness(), Liveness::Broken(expected.to_owned()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn parts_ending_because_the_agent_stops_are_no_failure() {
        let (watch_with, stop, health) = watching();
        let failed = watch_with.failed.clone();
        let core = Core {
            polling: until(&stop),
            supervising: until(&stop),
            upload: until(&stop),
        };
        let watching = tokio::spawn(watch(core, watch_with));
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(60), watching).await;
        assert!(matches!(stopped, Ok(Ok(None))), "{stopped:?}");
        assert!(!failed.is_cancelled());
        assert_eq!(health.liveness(), Liveness::Alive);
    }
}
