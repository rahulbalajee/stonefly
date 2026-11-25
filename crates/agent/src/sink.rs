//! What sessions hand the uploader: one reload round or one segment sample at a time, tagged
//! with the endpoint and the generation of the session that saw it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
pub struct ObservationSink {
    sender: mpsc::Sender<Observed>,
    dropped: QueueDrops,
}

/// Observations the sink could not hand over: the queue was full, or the uploader had gone.
/// Shared with the uploader, whose stats count them with its own drops, so the agent's
/// numbers account for every observation a session made.
#[derive(Debug, Clone, Default)]
pub struct QueueDrops(Arc<AtomicU64>);

impl QueueDrops {
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    fn add(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl ObservationSink {
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<Observed>) {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        (
            Self {
                sender,
                dropped: QueueDrops::default(),
            },
            receiver,
        )
    }

    /// What this sink (and every clone of it) has dropped.
    pub fn drops(&self) -> QueueDrops {
        self.dropped.clone()
    }

    /// Hands one observation over; `false` when it was dropped.
    pub fn emit(&self, observed: Observed) -> bool {
        match self.sender.try_send(observed) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped.add();
                metrics::counter!("stonefly_agent_observations_dropped_total", "reason" => "queue_full")
                    .increment(1);
                false
            }
            // The uploader has gone: the agent is stopping, or failed and is about to.
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.dropped.add();
                metrics::counter!("stonefly_agent_observations_dropped_total", "reason" => "stopped")
                    .increment(1);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use jiff::{SignedDuration, Timestamp};
    use stonefly_protocol::SampleOutcome;

    use super::*;

    fn sample(sequence: u64) -> Observed {
        Observed {
            endpoint_id: Uuid::from_u128(1),
            generation: 1,
            item: Item::Sample(Sample {
                rendition: "a.m3u8".to_owned(),
                sequence,
                started_at: Timestamp::UNIX_EPOCH,
                segment_duration: SignedDuration::from_secs(4),
                outcome: SampleOutcome::Downloaded {
                    time_to_first_byte: SignedDuration::ZERO,
                    total: SignedDuration::ZERO,
                    bytes: 1,
                },
                request: None,
            }),
        }
    }

    #[test]
    fn a_full_queue_drops_and_a_closed_one_refuses() {
        let (sink, mut receiver) = ObservationSink::channel(1);
        assert!(sink.emit(sample(1)));
        assert!(!sink.emit(sample(2)), "the queue holds one");
        assert_eq!(sink.drops().get(), 1);
        assert_eq!(receiver.try_recv().unwrap().item.observation_count(), 1);
        drop(receiver);
        assert!(!sink.emit(sample(3)));
        // Counted across clones: every session holds one.
        assert_eq!(sink.clone().drops().get(), 2);
        let poll = Item::Poll(Poll {
            ladder: None,
            renditions: Vec::new(),
        });
        assert_eq!(poll.observation_count(), 0);
    }
}
