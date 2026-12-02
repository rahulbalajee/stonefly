//! A tiny simulated live origin and agent, for replay and property tests.
//!
//! The origin publishes one segment every `segment` seconds, except while stalled; a stalled
//! encoder resumes with the next sequence number and a discontinuity, as a real one does. While
//! the encoder is slow it delivers segments less often than their duration, so the live edge
//! falls further behind the wall clock with every segment. The encoder's clock can step, with
//! or without a discontinuity to say so. Playlists report each discontinuity they list as a
//! timeline break, with how far the timestamps jump across it. A CDN cache in front of it serves
//! playlists up to `cache_ttl` seconds old; several caches with their own TTLs, read in turn or
//! at random ([`Spread`]), serve copies that can step back from one read to the next. By default
//! the agent reloads as RFC 8216 6.3.4 prescribes: one target duration after a read that saw a
//! change, half a target duration after one that did not; [`Pacing`] lists the other cadences an
//! agent might use.

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::probe::{
    Observations, ReadOutcome, RenditionRead, RenditionSnapshot, TimelineBreak,
};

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
    /// Spans during which the encoder runs slower than real time.
    pub slow: Vec<Slow>,
    /// Steps of the encoder's clock, in time order.
    pub steps: Vec<ClockStep>,
    pub window: u32,
    /// The target duration the playlist declares, in seconds; `None` for the segment duration
    /// rounded up, as a packager that keeps to RFC 8216 declares it. A stream may declare more
    /// (12 on 6 s segments has been seen live).
    pub declared_target: Option<f64>,
    /// Seconds between the moments the packager publishes, each time every segment completed
    /// since the last one; `None` publishes each segment as it completes. RFC 8216 6.2.1 lets
    /// a server publish a new version of the playlist between half and 1.5 target durations
    /// after the previous one, so bursts up to 1.5 target durations apart are compliant.
    pub publish_every: Option<f64>,
}

/// From `at` seconds after the epoch the encoder stamps every segment it publishes `by`
/// seconds later (earlier when negative) than before: its clock was set, or a failover landed
/// on a pipeline whose clock differs. When `signalled`, the first segment it publishes after
/// the step carries a discontinuity, as encoders that signal their steps do.
#[derive(Debug, Clone, Copy)]
pub struct ClockStep {
    pub at: f64,
    pub by: f64,
    pub signalled: bool,
}

/// From `from` to `until` seconds after the epoch the encoder delivers a segment every
/// `segment / rate` seconds while each segment still covers `segment` seconds of media: at a
/// `rate` of 0.9 the live edge falls behind by 0.1 s every second. When it ends the encoder
/// keeps its timeline, so the lag it built up stays (it does not catch up).
#[derive(Debug, Clone, Copy)]
pub struct Slow {
    pub from: f64,
    pub until: f64,
    pub rate: f64,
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
        self.declared_target.unwrap_or_else(|| self.segment.ceil())
    }

    /// The last moment at or before `t` the packager published.
    fn published_at(&self, t: f64) -> f64 {
        self.publish_every
            .map_or(t, |every| ((t / every).floor() * every).min(t))
    }

    fn stalled_at(&self, t: f64) -> Option<f64> {
        self.stalls
            .iter()
            .find(|(from, until)| t >= *from && t < *until)
            .map(|(_, until)| *until)
    }

    /// Wall-clock seconds between the segment published at `t` and the next one.
    fn interval_after(&self, t: f64) -> f64 {
        self.slow
            .iter()
            .find(|slow| t >= slow.from && t < slow.until)
            .map_or(self.segment, |slow| self.segment / slow.rate)
    }

    /// Every segment published up to `t` seconds after the epoch.
    fn published_until(&self, t: f64) -> Vec<Published> {
        let mut out = Vec::new();
        let mut next = self.segment;
        // The end of the next segment on the media timeline. It tracks the wall clock until the
        // encoder runs slow, and is set back to it when a stalled encoder restarts.
        let mut media_end = next - self.latency;
        let mut sequence = 0;
        let mut discontinuity = false;
        // How far the encoder's clock has stepped, and how many of the steps it has taken.
        let mut stepped = 0.0;
        let mut taken = 0;
        while next <= t {
            if let Some(until) = self.stalled_at(next) {
                next = until + self.segment;
                media_end = next - self.latency;
                discontinuity = true;
                continue;
            }
            while let Some(step) = self.steps.get(taken).filter(|step| step.at <= next) {
                stepped += step.by;
                discontinuity |= step.signalled;
                taken += 1;
            }
            out.push(Published {
                sequence,
                at: next,
                start: media_end - self.segment + stepped,
                discontinuity,
            });
            discontinuity = false;
            sequence += 1;
            next += self.interval_after(next);
            media_end += self.segment;
        }
        out
    }

    /// When the cache last refreshed at or before `t`: `t` itself without a cache.
    pub fn refreshed_at(&self, t: f64) -> f64 {
        if self.cache_ttl > 0.0 {
            let refreshed = ((t - self.cache_phase) / self.cache_ttl).floor() * self.cache_ttl
                + self.cache_phase;
            refreshed.min(t)
        } else {
            t
        }
    }

    /// The playlist a viewer gets at `t`: the origin's as of the cache's last refresh, listing
    /// what the packager had published by then.
    pub fn playlist_at(&self, t: f64) -> Option<RenditionSnapshot> {
        let published = self.published_until(self.published_at(self.refreshed_at(t)));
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
        // A break's jump needs the segment before it, which the window may have dropped.
        let timeline_breaks = listed
            .iter()
            .enumerate()
            .filter(|(_, segment)| segment.discontinuity)
            .map(|(index, segment)| TimelineBreak {
                sequence: segment.sequence,
                timestamp_jump: index
                    .checked_sub(1)
                    .and_then(|before| listed.get(before))
                    .map(|before| secs(segment.start - (before.start + self.segment))),
            })
            .collect();
        // As the HLS reader reports it: from the oldest segment listed, or the one after it
        // when a break precedes it, whose jump starts in a segment no longer listed.
        let oldest = listed.first()?;
        let timeline_breaks_known_from = oldest.sequence + u64::from(oldest.discontinuity);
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
            timeline_breaks,
            timeline_breaks_known_from,
            spec_warnings: Vec::new(),
            longest_segment_duration: Some(secs(self.segment)),
            skipped_segments: Some(0),
        })
    }
}

/// When the agent reloads a playlist, measured from the start of the previous load.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pacing {
    /// RFC 8216 6.3.4: one target duration after a load that saw a change, half a target
    /// duration after one that did not.
    Rfc,
    /// A fixed interval in seconds, whatever the load saw.
    Every(f64),
    /// RFC pacing with each interval scaled by a pseudo-random factor in `1 +- spread`, from a
    /// fixed seed so a run is reproducible.
    Jittered { spread: f64, seed: u64 },
}

/// Which of several CDN caches in front of one origin serves each read, as DNS round robin
/// hands out edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spread {
    /// The caches in turn: two reads in a row never come from the same copy.
    Alternate,
    /// A cache picked for each read from a xorshift sequence with this seed, so runs of reads
    /// from one copy come in every length.
    Shuffled(u64),
}

/// The agent's reads of one rendition from `from` to `until` seconds after the epoch, with
/// RFC 8216 pacing. `read_time` is how long each read takes.
pub fn agent_reads(
    origin: &Origin,
    rendition: &str,
    from: f64,
    until: f64,
    read_time: f64,
) -> Vec<RenditionRead> {
    agent_reads_paced(origin, rendition, from, until, read_time, Pacing::Rfc)
}

/// [`agent_reads`] with the reload cadence chosen by `pacing`.
pub fn agent_reads_paced(
    origin: &Origin,
    rendition: &str,
    from: f64,
    until: f64,
    read_time: f64,
    pacing: Pacing,
) -> Vec<RenditionRead> {
    agent_reads_through(
        std::slice::from_ref(origin),
        rendition,
        from,
        until,
        read_time,
        pacing,
        Spread::Alternate,
    )
}

/// [`agent_reads_paced`] through several caches in front of one origin: `copies` are the same
/// origin with different caches (TTL and phase), and `spread` picks the one serving each read.
/// The agent paces its reloads on what it saw, so a read that steps back to an older copy
/// counts as a change, as it does for a real agent.
pub fn agent_reads_through(
    copies: &[Origin],
    rendition: &str,
    from: f64,
    until: f64,
    read_time: f64,
    pacing: Pacing,
    spread: Spread,
) -> Vec<RenditionRead> {
    agent_reads_served(copies, rendition, from, until, read_time, pacing, spread)
        .into_iter()
        .map(|served| served.read)
        .collect()
}

/// A read and what the simulation knows of it and the probe does not: when the cache that
/// served it last refreshed, so its playlist is the origin's as of then.
#[derive(Debug, Clone)]
pub struct Served {
    pub read: RenditionRead,
    pub refreshed_at: Timestamp,
}

/// [`agent_reads_through`], each read with when the copy that served it last refreshed.
pub fn agent_reads_served(
    copies: &[Origin],
    rendition: &str,
    from: f64,
    until: f64,
    read_time: f64,
    pacing: Pacing,
    spread: Spread,
) -> Vec<Served> {
    let Some(origin) = copies.first() else {
        return Vec::new();
    };
    let mut reads = Vec::new();
    let mut t = from;
    let mut last: Option<u64> = None;
    let mut random = match pacing {
        Pacing::Jittered { seed, .. } => seed,
        Pacing::Rfc | Pacing::Every(_) => 0,
    };
    let mut turn = 0_usize;
    let mut pick = match spread {
        // Xorshift never leaves zero.
        Spread::Shuffled(seed) => seed.max(1),
        Spread::Alternate => 0,
    };
    while t < until {
        let copy = match spread {
            Spread::Alternate => turn % copies.len(),
            Spread::Shuffled(_) => {
                pick ^= pick << 13;
                pick ^= pick >> 7;
                pick ^= pick << 17;
                usize::try_from(pick % u64::try_from(copies.len()).unwrap()).unwrap()
            }
        };
        turn += 1;
        let served_at = t + read_time;
        let snapshot = copies[copy].playlist_at(served_at);
        let changed = match (&snapshot, last) {
            (Some(snapshot), Some(previous)) => snapshot.newest_sequence != previous,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if let Some(snapshot) = snapshot {
            last = Some(snapshot.newest_sequence);
            reads.push(Served {
                read: RenditionRead {
                    rendition: key(rendition),
                    started_at: plus(origin.epoch, t),
                    elapsed: secs(read_time),
                    outcome: ReadOutcome::Ok(snapshot),
                },
                refreshed_at: plus(origin.epoch, copies[copy].refreshed_at(served_at)),
            });
        }
        let rfc = if changed {
            origin.target()
        } else {
            origin.target() / 2.0
        };
        t += match pacing {
            Pacing::Rfc => rfc,
            Pacing::Every(interval) => interval,
            Pacing::Jittered { spread, .. } => {
                // A 64-bit linear congruential step (Knuth's MMIX constants); the top 53 bits
                // make a uniform number in [0, 1).
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "53 bits fit an f64 mantissa exactly"
                )]
                let unit = (random >> 11) as f64 / (1_u64 << 53) as f64;
                rfc * (1.0 + spread * (2.0 * unit - 1.0))
            }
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
