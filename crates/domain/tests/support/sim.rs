//! A tiny simulated live origin and agent, for replay and property tests.
//!
//! The origin publishes one segment every `segment` seconds, except while stalled; a stalled
//! encoder resumes with the next sequence number and a discontinuity, as a real one does. A CDN
//! cache in front of it serves playlists up to `cache_ttl` seconds old. The agent reloads as RFC
//! 8216 6.3.4 prescribes: one target duration after a read that saw a change, half a target
//! duration after one that did not.

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{Observations, ReadOutcome, RenditionRead, RenditionSnapshot};

use super::{key, plus, secs};

#[derive(Debug, Clone)]
pub struct Origin {
    pub epoch: Timestamp,
    /// Segment duration in seconds.
    pub segment: f64,
    /// Contribution, encoder and packager latency: how far behind the wall clock a segment's
    /// timestamps are when it is published.
    pub latency: f64,
    /// Oldest playlist a CDN may serve, in seconds; 0 for no cache.
    pub cache_ttl: f64,
    /// Offset of the cache's refresh cycle, in seconds.
    pub cache_phase: f64,
    /// Seconds since `epoch` during which the encoder publishes nothing.
    pub stalls: Vec<(f64, f64)>,
    pub window: u32,
}

#[derive(Debug, Clone, Copy)]
struct Published {
    sequence: u64,
    at: f64,
    start: f64,
    discontinuity: bool,
}

impl Origin {
    pub fn target(&self) -> f64 {
        self.segment.ceil()
    }

    fn stalled_at(&self, t: f64) -> Option<f64> {
        self.stalls
            .iter()
            .find(|(from, until)| t >= *from && t < *until)
            .map(|(_, until)| *until)
    }

    /// Every segment published up to `t` seconds after the epoch.
    fn published_until(&self, t: f64) -> Vec<Published> {
        let mut out = Vec::new();
        let mut next = self.segment;
        let mut sequence = 0;
        let mut discontinuity = false;
        while next <= t {
            if let Some(until) = self.stalled_at(next) {
                next = until + self.segment;
                discontinuity = true;
                continue;
            }
            out.push(Published {
                sequence,
                at: next,
                start: next - self.segment - self.latency,
                discontinuity,
            });
            discontinuity = false;
            sequence += 1;
            next += self.segment;
        }
        out
    }

    /// The playlist a viewer gets at `t`: the origin's as of the cache's last refresh.
    pub fn playlist_at(&self, t: f64) -> Option<RenditionSnapshot> {
        let served = if self.cache_ttl > 0.0 {
            ((t - self.cache_phase) / self.cache_ttl).floor() * self.cache_ttl + self.cache_phase
        } else {
            t
        };
        let published = self.published_until(served.min(t));
        let window = usize::try_from(self.window).unwrap();
        let listed = &published[published.len().saturating_sub(window)..];
        let newest = listed.last()?;
        let eligible: Vec<_> = listed
            .iter()
            .enumerate()
            .filter(|(index, segment)| {
                !segment.discontinuity
                    && !listed.get(index + 1).is_some_and(|next| next.discontinuity)
            })
            .collect();
        Some(RenditionSnapshot {
            target_duration: secs(self.target()),
            newest_sequence: newest.sequence,
            segment_count: u32::try_from(listed.len()).unwrap(),
            newest_segment_duration: secs(self.segment),
            newest_segment_start: Some(plus(self.epoch, newest.start)),
            mean_segment_duration: secs(self.segment),
            cadence_spread: (eligible.len() >= 2).then_some(SignedDuration::ZERO),
            ended: false,
            gaps: None,
            spec_warnings: Vec::new(),
        })
    }
}

/// The agent's reads of one rendition from `from` to `until` seconds after the epoch.
/// `read_time` is how long each read takes.
pub fn agent_reads(
    origin: &Origin,
    rendition: &str,
    from: f64,
    until: f64,
    read_time: f64,
) -> Vec<RenditionRead> {
    let mut reads = Vec::new();
    let mut t = from;
    let mut last: Option<u64> = None;
    while t < until {
        let snapshot = origin.playlist_at(t + read_time);
        let changed = match (&snapshot, last) {
            (Some(snapshot), Some(previous)) => snapshot.newest_sequence != previous,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if let Some(snapshot) = snapshot {
            last = Some(snapshot.newest_sequence);
            reads.push(RenditionRead {
                rendition: key(rendition),
                started_at: plus(origin.epoch, t),
                elapsed: secs(read_time),
                outcome: ReadOutcome::Ok(snapshot),
            });
        }
        t += if changed {
            origin.target()
        } else {
            origin.target() / 2.0
        };
    }
    reads
}

/// Groups reads into reports covering `every` seconds each, as an agent's uploader does.
pub fn batches(
    epoch: Timestamp,
    reads: Vec<RenditionRead>,
    every: f64,
    clock: SignedDuration,
) -> Vec<Observations> {
    let mut out: Vec<Observations> = Vec::new();
    let mut current_bucket = None;
    for read in reads {
        let offset = read.started_at.duration_since(epoch).as_secs_f64();
        let bucket = (offset / every).floor();
        if current_bucket != Some(bucket) {
            out.push(Observations {
                clock_offset: Some(clock),
                ..Observations::default()
            });
            current_bucket = Some(bucket);
        }
        if let Some(report) = out.last_mut() {
            report.rendition_reads.push(read);
        }
    }
    out
}
