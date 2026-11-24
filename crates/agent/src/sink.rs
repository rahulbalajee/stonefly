//! What sessions hand the uploader: one reload round or one segment sample at a time, tagged
//! with the endpoint and the generation of the session that saw it.

use stonefly_protocol::{Poll, Sample};
use tokio::sync::mpsc;
use uuid::Uuid;

/// One observation of one session.
#[derive(Debug, Clone, PartialEq)]
pub struct Observed {
    pub endpoint_id: Uuid,
    /// The generation of the assignment the session runs under, sent back with the report so
    /// ingestion can fence a session that lost it (ADR 0013).
    pub generation: i64,
    pub item: Item,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A reload round: the ladder read, when the round had one, and the rendition reads.
    Poll(Poll),
    Sample(Sample),
}

impl Item {
    /// Observations as the protocol counts them toward a batch's limit.
    pub fn observation_count(&self) -> usize {
        match self {
            Self::Poll(poll) => usize::from(poll.ladder.is_some()) + poll.renditions.len(),
            Self::Sample(_) => 1,
        }
    }
}

/// Where sessions put what they observe. Bounded: when the uploader cannot keep up (it is stuck
/// on a slow control plane and its own buffer is full), an observation is dropped and counted
/// rather than letting memory grow without end.
#[derive(Debug, Clone)]
pub struct ObservationSink(mpsc::Sender<Observed>);

impl ObservationSink {
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<Observed>) {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        (Self(sender), receiver)
    }

    /// Hands one observation over; `false` when it was dropped.
    pub fn emit(&self, observed: Observed) -> bool {
        match self.0.try_send(observed) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                metrics::counter!("stonefly_agent_observations_dropped_total", "reason" => "queue_full")
                    .increment(1);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}
