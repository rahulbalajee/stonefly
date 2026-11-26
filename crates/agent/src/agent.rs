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
    /// How long a stop may take, from the moment it begins (`STONEFLY_AGENT_SHUTDOWN_GRACE`).
    /// Its last [`DEREGISTER_FOR`] is kept for deregistration: the stages before it (polls,
    /// sessions, the final flush) share the rest and are cut short at its end, whatever they
    /// wait for. With the defaults the stop takes at most 10 s: polls end at once, sessions
    /// get up to 5 s (the supervisor's wait), the final flush up to 5 s (`drain_for`) but
    /// never past 7 s, and deregistration the last 3 s. The binary waits 2 s past the grace
    /// before it counts the stop as cut short (its `STOP_OVERRUN`), so 12 s, and the chart
    /// gives the pod 20 s (`agent.terminationGracePeriodSeconds`, which must exceed
    /// `agent.shutdownGraceSeconds` plus those 2 s); the rest is for the operations server and
    /// the exit.
    pub shutdown_grace: Duration,
}

/// The most a stopping agent spends deregistering: a few quick retries of a 5xx or a lost
/// connection. It is the end of the shutdown grace, kept for it (see
/// [`AgentSettings::shutdown_grace`]): without deregistration the agent's endpoints move one
/// liveness timeout after its last request, and read unknown meanwhile, which costs more than
/// the last seconds of observations a longer flush would have sent.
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
                stages_for: settings.shutdown_grace.saturating_sub(DEREGISTER_FOR),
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
    /// within the shutdown grace, with why the agent failed when a part of it had ended before
    /// (the process must then exit as failed); a failed agent deregisters too, as its
    /// replacement is a new agent anyway.
    pub async fn stop(self) -> Option<String> {
        let until = tokio::time::Instant::now() + self.shutdown_grace;
        self.health.stopping();
        // The watcher ends every stage by the grace less DEREGISTER_FOR.
        self.stop.cancel();
        let failure = match self.core.await {
            Ok(failure) => failure,
            Err(error) => Some(format!("watching the agent failed: {error}")),
        };
        // Only now: from the server's answer on, every request of this agent is refused as
        // unknown, so a batch still to send would be lost. The stages have left it at least
        // DEREGISTER_FOR of the grace (all of a shorter one).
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
    /// How long the stages of a stop may take together: the shutdown grace less
    /// [`DEREGISTER_FOR`].
    stages_for: Duration,
}

/// Waits for the agent to stop, or for one of its parts to end first: without the assignments
/// poll it probes stale assignments forever, without the supervisor it stops probing, and
/// without the uploader every report is dropped while it still polls, so its endpoints stay on
/// it and go unknown, all while it looks healthy. A part ending outside shutdown marks the
/// agent broken (`/livez` fails) and stops the rest. Then stops in order: polls, sessions, and
/// the uploader after it has sent what it holds, each cut short once the stages have taken
/// `stages_for`, so the deregistration after them keeps the rest of the grace. Returns why it
/// failed, if it did.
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
    let deadline = tokio::time::Instant::now() + watch.stages_for;
    watch.stop.cancel();
    if let Some(polling) = core.polling.take() {
        end_by(polling, deadline).await;
    }
    // The supervisor stops every session, waiting a few seconds for them, which closes the
    // uploader's queue.
    if let Some(supervising) = core.supervising.take() {
        end_by(supervising, deadline).await;
    }
    if let Some(upload) = core.upload.take() {
        // The sessions have ended or been given up on, and what they saw is queued: the
        // uploader sends it now (for up to its `drain_for`) rather than wait on a queue that a
        // session stuck past the supervisor's wait still holds open.
        watch.upload_stop.cancel();
        end_by(upload, deadline).await;
    }
    failure
}

/// Waits for a stage of the stop until `deadline`, then aborts it. A batch the uploader is
/// sending when it is aborted may still reach the server after the deregistration; it is
/// refused then, and the agent does not register again for it (see [`Link::deregister`]).
async fn end_by(mut part: JoinHandle<()>, deadline: tokio::time::Instant) {
    if tokio::time::timeout_at(deadline, &mut part).await.is_err() {
        part.abort();
        let _ = part.await;
    }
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
                stages_for: AgentSettings::default()
                    .shutdown_grace
                    .saturating_sub(DEREGISTER_FOR),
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

    #[tokio::test(start_paused = true)]
    async fn every_stage_of_a_stop_ends_by_the_grace_less_the_deregistration() {
        // A supervisor that never ends (sessions deaf to the stop) and an uploader that never
        // ends (a control plane that never answers): the stop still ends when the stages have
        // used the grace less DEREGISTER_FOR, the uploader cut and then aborted.
        let (watch_with, stop, health) = watching();
        let upload_stop = watch_with.upload_stop.clone();
        let deaf = || Some(tokio::spawn(std::future::pending::<()>()));
        let core = Core {
            polling: until(&stop),
            supervising: deaf(),
            upload: deaf(),
        };
        let watching = tokio::spawn(watch(core, watch_with));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let stopping = tokio::time::Instant::now();
        stop.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(60), watching).await;
        assert!(matches!(stopped, Ok(Ok(None))), "{stopped:?}");
        assert_eq!(
            stopping.elapsed(),
            AgentSettings::default().shutdown_grace - DEREGISTER_FOR
        );
        assert!(
            upload_stop.is_cancelled(),
            "the uploader was told to send what it holds"
        );
        assert_eq!(health.liveness(), Liveness::Alive);
    }
}
