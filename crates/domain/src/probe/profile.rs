//! Probe profiles: how much of a stream an agent fetches, and the thresholds its checks use.

use std::fmt;

use jiff::SignedDuration;

use crate::ValidationError;

/// The three built-in profiles. They differ in fetch volume (and so in CDN egress and origin
/// load), not in thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProfileKind {
    /// Top and bottom rendition, one segment a minute from the lowest. For fleet-wide coverage.
    Light,
    /// Every rendition, one segment per rendition a minute, staggered. The default.
    Standard,
    /// Every rendition, every new segment. For premium events.
    Full,
}

impl ProfileKind {
    pub const ALL: [Self; 3] = [Self::Light, Self::Standard, Self::Full];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Full => "full",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == raw.trim())
            .ok_or_else(|| {
                ValidationError::new("probe_profile", "must be one of light, standard, full")
            })
    }
}

impl fmt::Display for ProfileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which renditions an agent reloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenditionSelection {
    /// The highest and the lowest bandwidth.
    TopAndBottom,
    All,
}

/// Which segments an agent downloads and times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentSampling {
    /// The newest segment of the lowest rendition, at this interval.
    LowestEvery(SignedDuration),
    /// The newest segment of each rendition at this interval, staggered across renditions.
    EachRenditionEvery(SignedDuration),
    /// Every new segment of every rendition.
    EveryNewSegment,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeProfile {
    pub kind: ProfileKind,
    pub renditions: RenditionSelection,
    pub sampling: SegmentSampling,
    pub thresholds: Thresholds,
}

impl ProbeProfile {
    pub fn builtin(kind: ProfileKind) -> Self {
        let minute = SignedDuration::from_mins(1);
        let (renditions, sampling) = match kind {
            ProfileKind::Light => (
                RenditionSelection::TopAndBottom,
                SegmentSampling::LowestEvery(minute),
            ),
            ProfileKind::Standard => (
                RenditionSelection::All,
                SegmentSampling::EachRenditionEvery(minute),
            ),
            ProfileKind::Full => (RenditionSelection::All, SegmentSampling::EveryNewSegment),
        };
        Self {
            kind,
            renditions,
            sampling,
            thresholds: Thresholds::default(),
        }
    }
}

/// The numbers the checks judge by. Every field can be overridden per endpoint; `validate`
/// keeps an override from making a check meaningless.
///
/// Defaults come from rules that already ran in production: the NOC console's egress rule
/// (`blive_noc-console/internal/domain/egress.go`), the playback monitor page and
/// `NOC-scripts/live-stream-health.py`. ADR 0012 lists each source.
#[derive(Debug, Clone, PartialEq)]
pub struct Thresholds {
    /// Playlist not advancing for longer than this many target durations: warn. A playlist
    /// behind a CDN cache can legitimately show no new segment for about two.
    pub stall_warn_factor: f64,
    /// Not advancing for longer than this many target durations: fail.
    pub stall_fail_factor: f64,
    /// Production rate is judged once the reads of the live-edge window span at least this
    /// many target durations.
    pub rate_window_factor: f64,
    /// Fewer new segments than this share of the expected count: warn.
    pub rate_low_factor: f64,
    /// More new segments than this multiple of the expected count: warn.
    pub rate_high_factor: f64,
    /// How far back the live-edge trend looks, and how long a sequence restart stays reported.
    pub lag_window: SignedDuration,
    /// Samples the trend needs before it says anything.
    pub lag_trend_min_samples: u32,
    /// Time the trend's samples must span before it says anything: the larger of this and
    /// `lag_trend_min_span_segments` segment durations (see [`Self::lag_trend_min_span_for`]).
    pub lag_trend_min_span: SignedDuration,
    /// The trend's minimum span in segment durations, so a judgement of "steady" covers several
    /// segments, and several refreshes of a cached playlist.
    pub lag_trend_min_span_segments: f64,
    /// How far back, in target durations, the live edge's floor (its lowest lag) is taken from:
    /// at least the trend window. Growth is measured from the floor, so this sets the slowest
    /// fall behind the check catches, and how long a lag that rose and then held (an encoder
    /// back at real time without catching up, or a timeline that jumped back without the
    /// playlist signalling a break) is still called falling behind. An encoder at 0.97x real
    /// time needed up to about 98 target durations in the simulations (behind caches up to 2.5
    /// segments, at any reload cadence); 150 leaves half as much again. ADR 0012 has the
    /// trade-off measured.
    pub lag_growth_window_targets: f64,
    /// Margin, in target durations, on top of what a playlist's staleness can explain before a
    /// rise in the lag counts as falling behind. The bound itself is exact for one cache in
    /// front of an origin; the margin covers what it does not model, such as jitter in when the
    /// packager publishes a segment and in its timestamps. It is also the largest timestamp jump
    /// across a signalled timeline break that the live edge measures straight through (see
    /// [`Self::timeline_jump_tolerance_for`]).
    pub lag_growth_margin_targets: f64,
    /// Lag, in segment durations, above which growth fails the check. Below it the stream is
    /// tracking real time whatever the trend says.
    pub lag_behind_segments: f64,
    /// A steady lag above this many segment durations: `latency_high` warns (unusual latency,
    /// not a stall).
    pub lag_steady_warn_segments: f64,
    /// Timestamps ahead of the clock by more than this many segment durations:
    /// `timestamps_ahead` warns.
    pub lag_ahead_segments: f64,
    /// Live-edge lag is judged only when the agent's clock is within this of the server's.
    pub clock_offset_max: SignedDuration,
    /// Consecutive failed reads before warning.
    pub unreachable_warn_after: u32,
    /// Failing for longer than this, from the first to the latest failed read: fail.
    pub unreachable_fail_span: SignedDuration,
    /// Consecutive missing segment samples before failing (one is a warning).
    pub segment_missing_fail_after: u32,
    /// Download time over segment duration at or above this, sustained: warn.
    pub speed_warn_ratio: f64,
    /// At or above this, sustained: fail. A player cannot keep up.
    pub speed_fail_ratio: f64,
    /// Consecutive samples that make a speed ratio sustained.
    pub speed_consecutive: u32,
    /// Spread of segment durations at or above this: warn.
    pub cadence_spread: SignedDuration,
    /// A rendition missing from the ladder for this long is accepted as a ladder change.
    pub ladder_change_accept: SignedDuration,
    /// A rendition not read for this long is forgotten (the agent stopped reading it).
    pub rendition_retention: SignedDuration,
    /// No observations for longer than the larger of this and `staleness_factor` target
    /// durations: the endpoint becomes unknown.
    pub staleness_min: SignedDuration,
    pub staleness_factor: f64,
    /// A live playlist listing less than this many target durations: `window_short` warns.
    /// RFC 8216 section 6.2.2 requires at least three.
    pub window_min_targets: f64,
    /// A target duration at least this many times the longest segment listed, and at least
    /// `target_inflation_min` more: `target_duration_inflated` warns. Between healthy
    /// encoders (a target of the segment duration plus one, 1.17 at 6 s) and the inflated
    /// target seen live (12 on 6 s segments, 2.0).
    pub target_inflation_factor: f64,
    /// The least a target duration must exceed the longest segment by to be inflated, so short
    /// segments under a rounded-up target (3 on 2 s) stay quiet.
    pub target_inflation_min: SignedDuration,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            stall_warn_factor: 2.5,
            stall_fail_factor: 4.0,
            rate_window_factor: 2.0,
            rate_low_factor: 0.4,
            rate_high_factor: 2.0,
            lag_window: SignedDuration::from_mins(2),
            lag_trend_min_samples: 3,
            lag_trend_min_span: SignedDuration::from_secs(30),
            lag_trend_min_span_segments: 8.0,
            lag_growth_window_targets: 150.0,
            lag_growth_margin_targets: 0.25,
            lag_behind_segments: 3.0,
            lag_steady_warn_segments: 6.0,
            lag_ahead_segments: 1.0,
            clock_offset_max: SignedDuration::from_secs(1),
            unreachable_warn_after: 2,
            unreachable_fail_span: SignedDuration::from_secs(15),
            segment_missing_fail_after: 2,
            speed_warn_ratio: 0.8,
            speed_fail_ratio: 1.0,
            speed_consecutive: 2,
            cadence_spread: SignedDuration::from_secs(1),
            ladder_change_accept: SignedDuration::from_mins(5),
            rendition_retention: SignedDuration::from_mins(2),
            staleness_min: SignedDuration::from_secs(15),
            staleness_factor: 3.0,
            window_min_targets: 3.0,
            target_inflation_factor: 1.5,
            target_inflation_min: SignedDuration::from_secs(2),
        }
    }
}

impl Thresholds {
    /// Whether an agent clock this far off the server's (as the agent measured it) is close
    /// enough to judge the live edge by. `None` (not measured yet) is not. The offset is the
    /// agent's word, so any value is answered, its type's extremes included: compared by
    /// magnitude without negating, which overflows at the minimum.
    pub fn trusts_clock_offset(&self, offset: Option<SignedDuration>) -> bool {
        offset.is_some_and(|offset| offset.unsigned_abs() <= self.clock_offset_max.unsigned_abs())
    }

    /// The span the live-edge trend needs for segments of `segment` seconds.
    pub fn lag_trend_min_span_for(&self, segment: f64) -> SignedDuration {
        SignedDuration::try_from_secs_f64(segment * self.lag_trend_min_span_segments)
            .unwrap_or(self.lag_trend_min_span)
            .max(self.lag_trend_min_span)
    }

    /// How far back the production-rate check looks for its starting point: `lag_window`,
    /// stretched for long target durations so the rate window and two more reloads still fit.
    pub fn rate_horizon_for(&self, target: SignedDuration) -> SignedDuration {
        SignedDuration::try_from_secs_f64(target.as_secs_f64() * (self.rate_window_factor + 2.0))
            .unwrap_or(self.lag_window)
            .max(self.lag_window)
    }

    /// The live-edge window for segments of `segment` seconds: `lag_window`, stretched when
    /// long segments need a longer trend span than it holds.
    pub fn lag_window_for(&self, segment: f64) -> SignedDuration {
        let span = self.lag_trend_min_span_for(segment).as_secs_f64();
        SignedDuration::try_from_secs_f64(span * 1.5)
            .unwrap_or(self.lag_window)
            .max(self.lag_window)
    }

    /// How far back the live edge's floor is taken from, for a playlist with this target
    /// duration and segments of `segment` seconds: `lag_growth_window_targets` target durations,
    /// and never less than the trend window.
    pub fn lag_growth_window_for(&self, target: SignedDuration, segment: f64) -> SignedDuration {
        let trend = self.lag_window_for(segment);
        SignedDuration::try_from_secs_f64(target.as_secs_f64() * self.lag_growth_window_targets)
            .unwrap_or(trend)
            .max(trend)
    }

    /// The largest jump of the timestamps across a signalled timeline break that the live edge
    /// measures straight through, for a playlist with this target duration. A larger jump,
    /// either way, starts the measurement afresh as a sequence restart does. It is the growth
    /// margin (`lag_growth_margin_targets` target durations): a step back within it cannot pass
    /// for growth on its own, because the staleness bound already covers everything else a
    /// sighting can exceed the floor by, while a larger one can. Timestamps that run on across
    /// a break, over a loop of the same media or a well-made splice, jump by nothing more than
    /// rounding, far inside it.
    pub fn timeline_jump_tolerance_for(&self, target: SignedDuration) -> SignedDuration {
        // An absurd target cannot be turned into a duration; measuring through every break is
        // what the rule did before breaks were read at all.
        SignedDuration::try_from_secs_f64(target.as_secs_f64() * self.lag_growth_margin_targets)
            .unwrap_or(SignedDuration::MAX)
    }

    /// How old a copy of the playlist a CDN edge may serve on a healthy stream with this target
    /// duration: the stall tolerance (`stall_warn_factor` target durations). A cache that holds
    /// the playlist longer hides new segments for longer than `playlist_stalled` tolerates
    /// behind one edge, and behind several it can trail a fresher copy by more than
    /// [`Self::stale_copy_reach_for`] lets a stale copy and read as a restart. Once copies out
    /// of step show that a read may come from any edge, the live edge bounds when a new
    /// segment reached the copy read by this age, whichever edge served it.
    pub fn copy_age_max_for(&self, target: SignedDuration) -> SignedDuration {
        // An absurd target cannot be turned into a duration: then no age is too old.
        SignedDuration::try_from_secs_f64(target.as_secs_f64() * self.stall_warn_factor)
            .unwrap_or(SignedDuration::MAX)
    }

    /// How many segments a read's newest segment may trail the newest one already seen and
    /// still be taken for a stale copy of the playlist, from a CDN edge whose cache refilled
    /// earlier than another's, rather than for a restart or a failover: as many as the oldest
    /// copy holds ([`Self::copy_age_max_for`], the stall tolerance), rounded up, and at least
    /// one. A cache refilling every `T` seconds serves a copy at most `T` older than a fresher
    /// one's, so at most `T / segment` segments behind, rounded up; and a cache older than the
    /// stall tolerance is a fault `playlist_stalled` warns of even behind one edge. No copy a
    /// healthy edge serves steps back further, while a restart usually restarts the numbering
    /// far below. The playlist's window is no bound: it can hold hours of segments.
    pub fn stale_copy_reach_for(&self, target: SignedDuration, segment: f64) -> u64 {
        let segments = (self.copy_age_max_for(target).as_secs_f64() / segment).ceil();
        if segments.is_finite() && segments >= 1.0 {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "finite, at least one, and capped at u32::MAX before the conversion"
            )]
            let reach = segments.min(f64::from(u32::MAX)) as u64;
            reach
        } else {
            1
        }
    }

    /// Rejects values that would make a check meaningless: non-positive factors and durations,
    /// warn levels at or above fail levels, a rate band that excludes the expected rate.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let positive = [
            ("stall_warn_factor", self.stall_warn_factor),
            ("stall_fail_factor", self.stall_fail_factor),
            ("rate_window_factor", self.rate_window_factor),
            ("rate_low_factor", self.rate_low_factor),
            ("rate_high_factor", self.rate_high_factor),
            ("lag_growth_window_targets", self.lag_growth_window_targets),
            ("lag_growth_margin_targets", self.lag_growth_margin_targets),
            (
                "lag_trend_min_span_segments",
                self.lag_trend_min_span_segments,
            ),
            ("lag_behind_segments", self.lag_behind_segments),
            ("lag_steady_warn_segments", self.lag_steady_warn_segments),
            ("lag_ahead_segments", self.lag_ahead_segments),
            ("speed_warn_ratio", self.speed_warn_ratio),
            ("speed_fail_ratio", self.speed_fail_ratio),
            ("staleness_factor", self.staleness_factor),
            ("window_min_targets", self.window_min_targets),
            ("target_inflation_factor", self.target_inflation_factor),
        ];
        for (field, value) in positive {
            if !value.is_finite() || value <= 0.0 {
                return Err(ValidationError::new(field, "must be a number above zero"));
            }
        }
        let durations = [
            ("lag_window", self.lag_window),
            ("lag_trend_min_span", self.lag_trend_min_span),
            ("clock_offset_max", self.clock_offset_max),
            ("unreachable_fail_span", self.unreachable_fail_span),
            ("cadence_spread", self.cadence_spread),
            ("ladder_change_accept", self.ladder_change_accept),
            ("rendition_retention", self.rendition_retention),
            ("staleness_min", self.staleness_min),
            ("target_inflation_min", self.target_inflation_min),
        ];
        for (field, value) in durations {
            if value <= SignedDuration::ZERO {
                return Err(ValidationError::new(field, "must be longer than zero"));
            }
        }
        let counts = [
            ("lag_trend_min_samples", self.lag_trend_min_samples),
            ("unreachable_warn_after", self.unreachable_warn_after),
            (
                "segment_missing_fail_after",
                self.segment_missing_fail_after,
            ),
            ("speed_consecutive", self.speed_consecutive),
        ];
        for (field, value) in counts {
            if value == 0 {
                return Err(ValidationError::new(field, "must be at least 1"));
            }
        }
        let ordered = [
            (
                "stall_fail_factor",
                self.stall_warn_factor < self.stall_fail_factor,
            ),
            ("rate_low_factor", self.rate_low_factor < 1.0),
            ("rate_high_factor", self.rate_high_factor > 1.0),
            (
                "lag_steady_warn_segments",
                self.lag_behind_segments < self.lag_steady_warn_segments,
            ),
            (
                "speed_fail_ratio",
                self.speed_warn_ratio <= self.speed_fail_ratio,
            ),
            ("lag_window", self.lag_trend_min_span < self.lag_window),
            // At or below 1, every target duration would be inflated.
            (
                "target_inflation_factor",
                self.target_inflation_factor > 1.0,
            ),
        ];
        for (field, holds) in ordered {
            if !holds {
                return Err(ValidationError::new(
                    field,
                    "is inconsistent with its paired threshold (warn must stay below fail, \
                     the rate band must contain 1, the trend span must fit in its window, an \
                     inflation factor must exceed 1)",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_round_trip_through_their_names() {
        for kind in ProfileKind::ALL {
            assert_eq!(ProfileKind::parse(kind.as_str()).unwrap(), kind);
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(ProfileKind::parse(" full ").unwrap(), ProfileKind::Full);
        assert!(ProfileKind::parse("heavy").is_err());
    }

    #[test]
    fn builtin_profiles_differ_in_volume_not_thresholds() {
        let light = ProbeProfile::builtin(ProfileKind::Light);
        let standard = ProbeProfile::builtin(ProfileKind::Standard);
        let full = ProbeProfile::builtin(ProfileKind::Full);
        assert_eq!(light.renditions, RenditionSelection::TopAndBottom);
        assert_eq!(
            light.sampling,
            SegmentSampling::LowestEvery(SignedDuration::from_mins(1))
        );
        assert_eq!(standard.renditions, RenditionSelection::All);
        assert_eq!(
            standard.sampling,
            SegmentSampling::EachRenditionEvery(SignedDuration::from_mins(1))
        );
        assert_eq!(full.sampling, SegmentSampling::EveryNewSegment);
        assert_eq!(light.thresholds, full.thresholds);
        assert_eq!(standard.kind, ProfileKind::Standard);
    }

    #[test]
    fn default_thresholds_are_valid() {
        Thresholds::default().validate().unwrap();
    }

    #[test]
    fn a_timestamp_jump_within_the_growth_margin_is_measured_through() {
        let thresholds = Thresholds::default();
        assert_eq!(
            thresholds.timeline_jump_tolerance_for(SignedDuration::from_secs(4)),
            SignedDuration::from_secs(1)
        );
        assert_eq!(
            thresholds.timeline_jump_tolerance_for(SignedDuration::from_secs(6)),
            SignedDuration::from_millis(1_500)
        );
        let wider = Thresholds {
            lag_growth_margin_targets: 0.5,
            ..Thresholds::default()
        };
        assert_eq!(
            wider.timeline_jump_tolerance_for(SignedDuration::from_secs(6)),
            SignedDuration::from_secs(3)
        );
    }

    #[test]
    fn no_copy_is_older_than_the_stall_tolerance() {
        let thresholds = Thresholds::default();
        let age = |target: i64| thresholds.copy_age_max_for(SignedDuration::from_secs(target));
        // 2.5 target durations.
        assert_eq!(age(4), SignedDuration::from_secs(10));
        assert_eq!(age(6), SignedDuration::from_secs(15));
        assert_eq!(age(0), SignedDuration::ZERO);
        // A target too long to scale leaves no age too old.
        assert_eq!(age(i64::MAX), SignedDuration::MAX);
    }

    #[test]
    fn a_stale_copy_reaches_as_far_back_as_the_stall_tolerance_holds() {
        let thresholds = Thresholds::default();
        let reach = |target: i64, segment: f64| {
            thresholds.stale_copy_reach_for(SignedDuration::from_secs(target), segment)
        };
        // 2.5 target durations of segments, rounded up.
        assert_eq!(reach(4, 4.0), 3);
        assert_eq!(reach(4, 3.84), 3);
        assert_eq!(reach(6, 6.0), 3);
        assert_eq!(reach(6, 2.0), 8);
        assert_eq!(reach(1, 1.0), 3);
        // Unusable segment durations fall back to one segment.
        assert_eq!(reach(4, 0.0), 1);
        assert_eq!(reach(4, f64::NAN), 1);
        assert_eq!(reach(0, 4.0), 1);
        let tight = Thresholds {
            stall_warn_factor: 0.5,
            ..Thresholds::default()
        };
        assert_eq!(
            tight.stale_copy_reach_for(SignedDuration::from_secs(4), 4.0),
            1
        );
        assert_eq!(
            thresholds.stale_copy_reach_for(SignedDuration::from_secs(i64::MAX), 1e-9),
            u64::from(u32::MAX)
        );
    }

    #[test]
    fn the_live_edge_window_stretches_for_long_segments_only() {
        let thresholds = Thresholds::default();
        assert_eq!(
            thresholds.lag_trend_min_span_for(2.0),
            SignedDuration::from_secs(30)
        );
        assert_eq!(
            thresholds.lag_trend_min_span_for(6.0),
            SignedDuration::from_secs(48)
        );
        assert_eq!(thresholds.lag_window_for(6.0), SignedDuration::from_mins(2));
        assert_eq!(
            thresholds.lag_window_for(20.0),
            SignedDuration::from_secs(240)
        );
        assert_eq!(
            thresholds.lag_window_for(f64::NAN),
            SignedDuration::from_mins(2)
        );
        // The growth window is 150 target durations, never shorter than the trend window.
        assert_eq!(
            thresholds.lag_growth_window_for(SignedDuration::from_secs(6), 6.0),
            SignedDuration::from_mins(15)
        );
        assert_eq!(
            thresholds.lag_growth_window_for(SignedDuration::from_secs(1), 1.0),
            SignedDuration::from_secs(150)
        );
        let short = Thresholds {
            lag_growth_window_targets: 1.0,
            ..Thresholds::default()
        };
        assert_eq!(
            short.lag_growth_window_for(SignedDuration::from_secs(6), 6.0),
            SignedDuration::from_mins(2)
        );
        assert_eq!(
            thresholds.lag_growth_window_for(SignedDuration::from_secs(6), f64::NAN),
            SignedDuration::from_mins(15)
        );
    }

    #[test]
    fn validation_names_the_field_it_rejects() {
        let defaults = Thresholds::default;
        let cases = [
            (
                "stall_warn_factor",
                Thresholds {
                    stall_warn_factor: 0.0,
                    ..defaults()
                },
            ),
            (
                "rate_high_factor",
                Thresholds {
                    rate_high_factor: f64::NAN,
                    ..defaults()
                },
            ),
            (
                "lag_growth_window_targets",
                Thresholds {
                    lag_growth_window_targets: 0.0,
                    ..defaults()
                },
            ),
            (
                "lag_growth_margin_targets",
                Thresholds {
                    lag_growth_margin_targets: -0.5,
                    ..defaults()
                },
            ),
            (
                "lag_window",
                Thresholds {
                    lag_window: SignedDuration::ZERO,
                    ..defaults()
                },
            ),
            (
                "staleness_min",
                Thresholds {
                    staleness_min: SignedDuration::from_secs(-1),
                    ..defaults()
                },
            ),
            (
                "speed_consecutive",
                Thresholds {
                    speed_consecutive: 0,
                    ..defaults()
                },
            ),
            (
                "stall_fail_factor",
                Thresholds {
                    stall_fail_factor: 2.0,
                    ..defaults()
                },
            ),
            (
                "rate_low_factor",
                Thresholds {
                    rate_low_factor: 1.5,
                    ..defaults()
                },
            ),
            (
                "rate_high_factor",
                Thresholds {
                    rate_high_factor: 0.9,
                    ..defaults()
                },
            ),
            (
                "lag_steady_warn_segments",
                Thresholds {
                    lag_steady_warn_segments: 2.0,
                    ..defaults()
                },
            ),
            (
                "speed_fail_ratio",
                Thresholds {
                    speed_warn_ratio: 1.2,
                    ..defaults()
                },
            ),
            (
                "lag_window",
                Thresholds {
                    lag_trend_min_span: SignedDuration::from_mins(3),
                    ..defaults()
                },
            ),
            (
                "window_min_targets",
                Thresholds {
                    window_min_targets: 0.0,
                    ..defaults()
                },
            ),
            (
                "target_inflation_factor",
                Thresholds {
                    target_inflation_factor: f64::INFINITY,
                    ..defaults()
                },
            ),
            (
                "target_inflation_factor",
                Thresholds {
                    target_inflation_factor: 1.0,
                    ..defaults()
                },
            ),
            (
                "target_inflation_min",
                Thresholds {
                    target_inflation_min: SignedDuration::ZERO,
                    ..defaults()
                },
            ),
        ];
        for (field, thresholds) in cases {
            let err = thresholds.validate().unwrap_err();
            assert_eq!(err.field, field, "{err}");
        }
    }
}
