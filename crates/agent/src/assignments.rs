//! The assignments long poll: the agent's heartbeat and its source of work.
//!
//! The server holds a poll up to its liveness timeout less 5 s (10 s by default) and answers
//! early when the set changes or a probe test waits. Only a request's arrival is a heartbeat,
//! not the time it is held (ADR 0013), so this loop polls again as soon as an answer arrives,
//! with nothing in between: the gap between two arrivals is the hold plus a round trip, well
//! inside the liveness timeout. It sends back the version of the set it holds, and hands the
//! supervisor each new set and each probe test. A failed poll is retried within a few
//! seconds, so a short outage of the control plane moves nothing; the agent's batches, which
//! are heartbeats too, keep coming meanwhile.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backoff::Backoff;
use crate::control::ControlError;
use crate::health::Health;
use crate::link::Link;
use crate::supervisor::Event;

/// How registration is retried, at start and after `unknown_agent`: refused with
/// `too_many_agents` it can take a liveness timeout or more for a stopped agent to age out, so
/// the waits grow to half a minute.
fn registration_backoff() -> Backoff {
    Backoff::new(Duration::from_secs(1), Duration::from_secs(30))
}

/// Registers, retrying until it works or `stop` is cancelled; `false` when stopped first.
pub async fn register(link: &Link, health: &Health, stop: &CancellationToken) -> bool {
    let mut backoff = registration_backoff();
    loop {
        let answer = tokio::select! {
            biased;
            () = stop.cancelled() => return false,
            answer = link.register() => answer,
        };
        match answer {
            Ok(_) => {
                health.registered(link.liveness_timeout());
                return true;
            }
            Err(error) => {
                log_failure("registration", &error);
                health.failed(error.to_string());
                let wait = backoff.next_wait();
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return false,
                    () = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

/// Polls until `stop` is cancelled or the supervisor has gone.
pub async fn poll_assignments(
    link: Arc<Link>,
    events: mpsc::UnboundedSender<Event>,
    health: Health,
    stop: CancellationToken,
) {
    let mut version: Option<String> = None;
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(5));
    // A poll answered `unknown_agent` registers again; refused for the token's cap, that waits
    // as registration does rather than every few seconds.
    let mut registering = registration_backoff();
    loop {
        health.poll_sent();
        let answer = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            answer = link.poll(version.as_deref()) => answer,
        };
        match answer {
            Ok(answer) => {
                backoff.reset();
                registering.reset();
                health.polled();
                metrics::counter!("stonefly_agent_polls_total", "outcome" => "answered")
                    .increment(1);
                if let Some(set) = answer.assignments
                    && events.send(Event::Assignments(set)).is_err()
                {
                    return;
                }
                if !answer.probe_tests.is_empty()
                    && events.send(Event::ProbeTests(answer.probe_tests)).is_err()
                {
                    return;
                }
                version = Some(answer.version);
            }
            Err(error) => {
                metrics::counter!("stonefly_agent_polls_total", "outcome" => "failed").increment(1);
                log_failure("assignments poll", &error);
                health.failed(error.to_string());
                let wait = if matches!(error, ControlError::TooManyAgents(_)) {
                    registering.next_wait()
                } else {
                    backoff.next_wait()
                };
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

fn log_failure(call: &'static str, error: &ControlError) {
    match error {
        ControlError::Unauthenticated | ControlError::Refused { .. } => {
            tracing::error!(call, error = %error, "the control plane refused the agent");
        }
        ControlError::TooManyAgents(_) => {
            tracing::warn!(
                call,
                error = %error,
                "the agent token is at its cap of live agents; retrying with backoff while \
                 agents that stopped age out"
            );
        }
        ControlError::UnknownAgent
        | ControlError::StaleGeneration(_)
        | ControlError::TooLarge(_)
        | ControlError::Unavailable(_) => {
            tracing::warn!(call, error = %error, "the control plane call failed; retrying");
        }
    }
}
