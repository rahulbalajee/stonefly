//! Transport monitoring of live streams.
//!
//! An agent reads a stream like a careful player and reports what it saw: [`LadderRead`]s of
//! the ladder (the HLS multivariant playlist), [`RenditionRead`]s of each rendition's segment
//! list and [`SegmentSample`]s of downloaded segments. [`EndpointState`] records them in an
//! [`EndpointHistory`], runs a [`CheckSet`] over it, and derives one [`Status`].
//!
//! Everything here is a pure function of the observations and their timestamps. Nothing reads
//! a clock: "now" is passed in, so the same observations give the same verdict on any API
//! replica.
//!
//! The model is format neutral. A rendition read is one reload of an HLS media playlist today
//! and of a DASH representation later; the checks and the state machine do not change. New
//! kinds of checks implement [`Check`] and join a [`CheckSet`].

mod check;
mod checks;
mod descriptions;
mod history;
mod observation;
mod profile;
mod rendition;
mod state;
mod status;

pub use check::{Check, CheckKind, CheckResult, CheckSeverities, Level, Severity, Verdict};
pub use checks::{
    CadenceIrregular, CheckSet, LatencyHigh, LiveEdge, ManifestInvalid, ManifestUnreachable,
    PlaylistStalled, ProductionRate, RenditionMissing, SegmentExceedsTarget, SegmentMissing,
    SegmentSlow, SpecBreach, StreamEnded, TargetDurationInflated, TimestampsAhead, WindowShort,
};
pub use history::{
    EndpointHistory, FailureRun, LadderGap, LadderHistory, LagReading, LagSample, MissingSegment,
    Progress, RenditionHistory, Restart, SegmentRuns, StaleCopy, TimelineReset, TimelineStep,
    UnseenSegments,
};
pub use observation::{
    FailureKind, FetchFailure, LadderOutcome, LadderRead, LadderSnapshot, Observations,
    PlaylistKind, ReadOutcome, RenditionRead, RenditionSnapshot, SampleOutcome, SegmentGaps,
    SegmentSample, SpecWarning, TimelineBreak,
};
pub use profile::{ProbeProfile, ProfileKind, RenditionSelection, SegmentSampling, Thresholds};
pub use rendition::RenditionKey;
pub use state::{EndpointState, Judging};
pub use status::{Status, StatusChange, channel_status};
