//! The assignments long poll: the agent's heartbeat and its source of work.
//!
//! The server holds a poll up to 25 s and answers early when the set changes or a probe test
//! waits; every look at it counts as a heartbeat (ADR 0013). This loop polls again as soon as
//! an answer arrives, sends back the version of the set it holds, and hands the supervisor
//! each new set and each probe test. A failed poll is retried within a few seconds, well
//! inside the 15 s liveness timeout, so a short outage of the control plane moves nothing.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backoff::Backoff;
use crate::control::ControlError;
use crate::health::Health;
use crate::link::Link;
use crate::supervisor::Event;

/// Registers, retrying until it works or `stop` is cancelled; `false` when stopped first.
pub async fn register(link: &Link, health: &Health, stop: &CancellationToken) -> bool {
    let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(30));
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
                let wait = backoff.next_wait();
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
        ControlError::UnknownAgent
        | ControlError::StaleGeneration(_)
        | ControlError::TooLarge(_)
        | ControlError::Unavailable(_) => {
            tracing::warn!(call, error = %error, "the control plane call failed; retrying");
        }
    }
}
