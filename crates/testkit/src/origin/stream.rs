//! One stream at run time: its configuration, its timeline and the faults in force. Requests
//! are answered here as plain data; `server` turns the answers into HTTP.
//!
//! What a playlist shows is decided by one moment, its view: now, held back by a stale cache
//! and by a freeze, then mapped onto the stream's media clock, which a drift slows. Every
//! fault moves the view continuously when it is applied and only forwards when it is removed,
//! so the newest segment a client sees never goes back. A view that is held does not move at
//! all while it is held:
//!
//! - the media clock keeps the rate each moment had (`MediaClock`), so a drift replaced or
//!   cleared after a playlist froze or a cache filled leaves that playlist as it was;
//! - a view is a moment, an instant and the fault changes made before it, so a change made
//!   later at the same instant does not reach back into it either;
//! - a playlist two freezes hold stays where the first stopped it until neither holds it.
//!
//! Sequence jumps and PDT skews do not move a view: they label the segments every view lists,
//! frozen and cached ones included, at once. That is the fault, and it keeps one numbering at
//! a time, so a segment URI always names one segment. A signalled PDT skew is the exception
//! that labels nothing already produced: the encoder steps its clock at the segment it is
//! producing, says so with a discontinuity, and the steps stay in the stream's history.
//!
//! A gap or an irregular cadence shapes the segments produced from the moment it is applied,
//! read on the live media clock and never on a held view: a freeze or a cache holds what the
//! playlists show, not what the stream produces, so a fault applied while one holds them
//! leaves alone every segment completed before it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::config::{Name, StreamConfig};
use super::faults::{
    ActiveFault, Anchor, ConnectionMode, Effects, Failure, Fault, FaultError, Freeze, Request,
    Slow, Stale, Token,
};
use super::media_clock::{MediaClock, Moment};
use super::playlists::{
    MediaInputs, Window, media_playlist, multivariant_playlist, published, unpublished,
};
use super::timeline::{ClockSteps, Discontinuities, Timeline};

/// What the control API reports about a stream.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamStatus {
    pub stream: String,
    /// The origin's clock when the status was taken.
    pub now: Timestamp,
    /// The stream's own target duration, its segment duration rounded up. An
    /// `inflated_target` in `faults` declares another in the media playlists.
    pub target_duration: u64,
    /// The newest media sequence number the origin has produced (what a playlist lists without
    /// a stale cache in between); `None` before the first segment completes.
    pub newest_sequence: Option<u64>,
    /// When a stall or an end of stream froze every rendition's playlist.
    pub frozen_since: Option<Timestamp>,
    /// Renditions whose playlist froze apart from the whole stream, with when each stopped:
    /// the ones a stall holds on their own, and the ones that stopped before the whole stream
    /// froze, which stay where they stopped while that freeze holds them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub frozen_renditions: BTreeMap<String, Timestamp>,
    /// The faults in force, in the order they were applied.
    pub faults: Vec<ActiveFault>,
}

/// How a request is answered, before HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer<T> {
    Serve(T),
    /// 403: the stream requires a token the request did not carry.
    Forbidden,
    /// An injected error status.
    Status(u16),
    /// 404, with the reason for the logs and the body.
    NotFound(&'static str),
    /// Close the connection without a response.
    Reset,
    /// Answer nothing until the client gives up.
    Hang,
}

/// The credentials a request presented.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Credentials<'a> {
    pub(crate) bearer: Option<&'a str>,
    pub(crate) query: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlaylistBody {
    pub(crate) text: String,
    /// Whole seconds since a cached copy was filled, for the `Age` header; `None` when no
    /// cache is in between.
    pub(crate) age: Option<u64>,
    /// Close the connection halfway through the body.
    pub(crate) cut: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentPlan {
    /// Timeline index of the segment to serve.
    pub(crate) index: u64,
    pub(crate) slow: Option<Slow>,
    /// Close the connection halfway through the body.
    pub(crate) cut: bool,
}

#[derive(Debug)]
pub(crate) struct StreamRuntime {
    config: StreamConfig,
    timeline: Timeline,
    discontinuities: Discontinuities,
    state: Mutex<FaultState>,
}

/// Everything the faults keep. It lives in process memory only, so the origin runs as one
/// replica: a second one, or a restart, would not know of a fault applied here.
#[derive(Debug, Default)]
struct FaultState {
    faults: Vec<ActiveFault>,
    /// When freezing faults (a stall, an end of stream) began holding playlists still: under
    /// `None` for every rendition, under a name for that rendition alone. A rendition's entry
    /// stays while the whole stream's freeze holds it from an earlier instant than its own.
    frozen: Frozen,
    /// Playlists a freeze held or a drift left behind, whose segments stay available after
    /// the freeze ends or the drift is cleared.
    released: Vec<Released>,
    /// The stream's media clock, with the drifts applied, replaced and cleared so far.
    clock: MediaClock,
    /// The signalled steps of the encoder's clock made so far.
    steps: ClockSteps,
    /// The fault changes made so far (faults applied, kinds cleared), which order the moments
    /// of one instant.
    changes: u64,
}

/// The moment each freeze began.
type Frozen = BTreeMap<Option<Name>, Moment>;

/// The segments of a playlist a freeze held or a drift left behind, kept available after the
/// freeze ends or the drift is cleared for their duration plus the playlist's (RFC 8216
/// section 6.2.2), however far behind the wall clock they are.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Released {
    /// `None` for every rendition.
    rendition: Option<Name>,
    first: u64,
    newest: u64,
    until: Timestamp,
}

impl Released {
    fn holds(&self, rendition: &str, index: u64, now: Timestamp) -> bool {
        now < self.until
            && (self.first..=self.newest).contains(&index)
            && self
                .rendition
                .as_ref()
                .is_none_or(|name| name.as_str() == rendition)
    }
}

impl StreamRuntime {
    /// `None` when the configuration has no valid timeline; validated configurations do.
    pub(crate) fn new(config: StreamConfig, loop_length: Option<u64>) -> Option<Self> {
        let timeline = config.timeline()?;
        Some(Self {
            config,
            timeline,
            discontinuities: Discontinuities::new(loop_length),
            state: Mutex::new(FaultState::default()),
        })
    }

    pub(crate) fn config(&self) -> &StreamConfig {
        &self.config
    }

    fn lock(&self) -> MutexGuard<'_, FaultState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn multivariant(&self, credentials: Credentials<'_>) -> Answer<PlaylistBody> {
        let state = self.lock();
        let effects = Effects::of(&state.faults, Request::Multivariant);
        let Some(query) = admit(effects.token, credentials) else {
            return Answer::Forbidden;
        };
        if let Some(answer) = broken(effects.failure) {
            return answer;
        }
        let playlist = multivariant_playlist(&self.config, &effects.dropped, &query);
        Answer::Serve(PlaylistBody {
            text: playlist.render(),
            age: None,
            cut: cut(effects.failure),
        })
    }

    pub(crate) fn media(
        &self,
        rendition: &str,
        now: Timestamp,
        credentials: Credentials<'_>,
    ) -> Answer<PlaylistBody> {
        let state = self.lock();
        let effects = Effects::of(&state.faults, Request::Media(rendition));
        let Some(query) = admit(effects.token, credentials) else {
            return Answer::Forbidden;
        };
        if self.config.rendition(rendition).is_none() {
            return Answer::NotFound("no such rendition");
        }
        if let Some(answer) = broken(effects.failure) {
            return answer;
        }
        let (as_of, age) = self.cached(effects.stale, now);
        let view = state
            .clock
            .at(frozen_view(frozen_for(&state.frozen, rendition), as_of));
        let Some(window) = Window::at(
            &self.timeline,
            self.config.window,
            view,
            effects.sequence_offset,
        ) else {
            return Answer::NotFound("the stream has not started");
        };
        let text = media_playlist(&MediaInputs {
            timeline: &self.timeline,
            window,
            end_list: effects.end_list,
            sequence_offset: effects.sequence_offset,
            pdt_skew: effects.pdt_skew,
            discontinuities: self.discontinuities,
            steps: &state.steps,
            query: &query,
            gaps_from: effects.gaps_from,
            cadence: effects.cadence,
            defect: effects.defect,
            target_duration: effects.target_duration,
        });
        Answer::Serve(PlaylistBody {
            text,
            age: age.map(whole_seconds),
            cut: cut(effects.failure),
        })
    }

    pub(crate) fn segment(
        &self,
        rendition: &str,
        file: &str,
        now: Timestamp,
        credentials: Credentials<'_>,
    ) -> Answer<SegmentPlan> {
        let state = self.lock();
        let effects = Effects::of(&state.faults, Request::Segment(rendition));
        if admit(effects.token, credentials).is_none() {
            return Answer::Forbidden;
        }
        if self.config.rendition(rendition).is_none() {
            return Answer::NotFound("no such rendition");
        }
        if let Some(answer) = broken(effects.failure) {
            return answer;
        }
        let Some(index) = segment_number(file)
            .and_then(|sequence| unpublished(sequence, effects.sequence_offset))
        else {
            return Answer::NotFound("not a segment name");
        };
        // Segments are what the origin holds now: a cached playlist is at most a playlist's
        // duration old, and the window keeps that much behind it. What a freeze held or a
        // drift's catch-up skipped is in `released`.
        let view = state.clock.at(frozen_view(
            frozen_for(&state.frozen, rendition),
            Moment::live(now),
        ));
        let in_window = Window::at(
            &self.timeline,
            self.config.window,
            view,
            effects.sequence_offset,
        )
        .is_some_and(|window| {
            (window.oldest_available(self.config.window)..=window.newest).contains(&index)
        });
        let released = state
            .released
            .iter()
            .any(|held| held.holds(rendition, index, now));
        if !(in_window || released) {
            return Answer::NotFound("the segment is outside the window");
        }
        if effects.gaps_from.is_some_and(|from| index >= from) {
            return Answer::NotFound("the segment is declared as a gap");
        }
        Answer::Serve(SegmentPlan {
            index,
            slow: effects.slow,
            cut: cut(effects.failure),
        })
    }

    pub(crate) fn apply(&self, fault: Fault, now: Timestamp) -> Result<StreamStatus, FaultError> {
        fault.validate(&self.config)?;
        let mut state = self.lock();
        let moment = Moment {
            at: now,
            changes: state.changes.saturating_add(1),
        };
        // Anchored on the live media clock, never on a held view: a freeze or a cache holds
        // what the playlists show, not what the stream produces, so the segments completed
        // while one held them predate this fault and come back unshaped when it ends.
        let anchor = Anchor {
            segment: self.timeline.completed(state.clock.at(moment)),
            moment,
        };
        let mut clock = state.clock.clone();
        if let Fault::Drift { rate } = &fault {
            clock.drift(*rate, moment);
        }
        let replaced = fault.slot();
        let mut faults: Vec<ActiveFault> = state
            .faults
            .iter()
            .filter(|active| active.fault.slot() != replaced)
            .cloned()
            .collect();
        if let Fault::DropRendition { rendition } = &fault {
            let mut dropped: HashSet<&Name> = faults
                .iter()
                .filter_map(|active| {
                    if let Fault::DropRendition { rendition } = &active.fault {
                        Some(rendition)
                    } else {
                        None
                    }
                })
                .collect();
            dropped.insert(rendition);
            if dropped.len() >= self.config.renditions.len() {
                return Err(FaultError::Invalid(format!(
                    "{rendition} is the last rendition in the ladder; an empty multivariant \
                     playlist is invalid (inject an http_status on the multivariant instead)"
                )));
            }
        }
        let kind = fault.kind();
        faults.push(ActiveFault {
            fault,
            applied_at: now,
            anchor,
        });
        // A freeze already in force keeps its start; a new one starts now, unless the playlist
        // it names is held already, and then it holds it where it stands.
        let mut frozen = state.frozen.clone();
        for key in frozen_keys(&faults) {
            if !frozen.contains_key(&key) {
                let rendition = key.as_ref().map_or("", Name::as_str);
                let since = frozen_for(&frozen, rendition).unwrap_or(moment);
                frozen.insert(key, since);
            }
        }
        self.check_numbering(&faults, &frozen, &clock, now)?;

        state.steps.step(anchor.segment, signalled_clock(&faults));
        state.faults = faults;
        state.frozen = frozen;
        state.clock = clock;
        state.changes = moment.changes;
        prune(&mut state.released, now);
        self.forget_unseen(&mut state, now);
        tracing::info!(stream = %self.config.name, fault = kind, "fault applied");
        Ok(self.status_of(&state, now))
    }

    /// Removes the faults of one `kind`, or every fault. A playlist no fault freezes any more
    /// resumes at the wall-clock window, and so does a drifted one; the segments of the
    /// playlist either left behind stay available for a while.
    pub(crate) fn remove(&self, kind: Option<&str>, now: Timestamp) -> StreamStatus {
        let mut state = self.lock();
        state.changes = state.changes.saturating_add(1);
        let moment = Moment {
            at: now,
            changes: state.changes,
        };
        // The segment being produced as the change is made, on the live media clock before a
        // drift's catch-up: where a signalled clock step back lands.
        let producing = self.timeline.completed(state.clock.at(moment));
        let window_at = |view: Timestamp| Window::at(&self.timeline, self.config.window, view, 0);
        let held: Vec<(Option<Name>, Option<Window>)> = state
            .frozen
            .iter()
            .map(|(key, since)| (key.clone(), window_at(state.clock.at(*since))))
            .collect();
        let live = window_at(state.clock.at(Moment::live(now)));
        let drifting = |faults: &[ActiveFault]| {
            faults
                .iter()
                .any(|active| matches!(active.fault, Fault::Drift { .. }))
        };
        let drifted = drifting(&state.faults);
        state
            .faults
            .retain(|active| kind.is_some_and(|kind| active.fault.kind() != kind));
        let offset = signalled_clock(&state.faults);
        state.steps.step(producing, offset);
        let until = now
            .checked_add(
                self.playlist_duration()
                    .saturating_add(self.timeline.segment_duration()),
            )
            .unwrap_or(Timestamp::MAX);
        let release = |rendition: Option<Name>, window: Window| Released {
            rendition,
            first: window.oldest_available(self.config.window),
            newest: window.newest,
            until,
        };
        if drifted && !drifting(&state.faults) {
            state.clock.resume(moment);
            // The catch-up takes the whole drifted window out of the playlist at once. Its
            // segments stay available like those of a freeze that ends, for the clients and
            // caches still holding a playlist from before.
            if let Some(window) = live {
                state.released.push(release(None, window));
            }
        }
        let still = frozen_keys(&state.faults);
        // The whole stream's freeze, if it goes on: a rendition that stopped before it stays
        // where it stopped, even once its own stall ends.
        let whole = still
            .contains(&None)
            .then(|| state.frozen.get(&None).copied())
            .flatten();
        for (key, window) in held {
            let earlier = whole.is_some_and(|whole| {
                key.is_some() && state.frozen.get(&key).is_some_and(|since| *since < whole)
            });
            if still.contains(&key) || earlier {
                continue;
            }
            state.frozen.remove(&key);
            if let Some(window) = window {
                state.released.push(release(key, window));
            }
        }
        prune(&mut state.released, now);
        self.forget_unseen(&mut state, now);
        tracing::info!(stream = %self.config.name, kind = kind.unwrap_or("all"), "faults cleared");
        self.status_of(&state, now)
    }

    pub(crate) fn status(&self, now: Timestamp) -> StreamStatus {
        let state = self.lock();
        self.status_of(&state, now)
    }

    fn status_of(&self, state: &FaultState, now: Timestamp) -> StreamStatus {
        let effects = Effects::of(&state.faults, Request::Multivariant);
        let view = state.clock.at(frozen_view(
            frozen_for(&state.frozen, ""),
            Moment::live(now),
        ));
        StreamStatus {
            stream: self.config.name.to_string(),
            now,
            target_duration: self.timeline.target_duration(),
            newest_sequence: self
                .timeline
                .newest(view)
                .and_then(|newest| published(newest, effects.sequence_offset)),
            frozen_since: state.frozen.get(&None).map(|since| since.at),
            frozen_renditions: state
                .frozen
                .iter()
                .filter_map(|(key, since)| Some((key.as_ref()?.to_string(), since.at)))
                .collect(),
            faults: state.faults.clone(),
        }
    }

    /// Refuses a set of faults that would number a listed segment below zero. A negative
    /// sequence jump shifts every number down; the oldest segment any playlist lists from now
    /// on is the first of the window at the earliest view in force now, because views only
    /// move forward. Refusing here keeps every playlist a full window, never a clipped one
    /// or a "not started" answer from a stream that has started.
    fn check_numbering(
        &self,
        faults: &[ActiveFault],
        frozen: &Frozen,
        clock: &MediaClock,
        now: Timestamp,
    ) -> Result<(), FaultError> {
        let effects = Effects::of(faults, Request::Multivariant);
        let by = effects.sequence_offset;
        if by >= 0 {
            return Ok(());
        }
        let earliest = self.earliest_view(effects.stale, frozen, now);
        let first = self
            .timeline
            .newest(clock.at(earliest))
            .map_or(0, |newest| {
                newest.saturating_sub(u64::from(self.config.window) - 1)
            });
        if published(first, by).is_none() {
            return Err(FaultError::Invalid(format!(
                "a jump of {by} would number segment {first}, the oldest a playlist lists, \
                 below zero"
            )));
        }
        Ok(())
    }

    /// The earliest moment any playlist of the stream shows at `now`. Views only move
    /// forward, so no playlist shows an earlier one from now on.
    fn earliest_view(&self, stale: Option<Stale>, frozen: &Frozen, now: Timestamp) -> Moment {
        let (as_of, _) = self.cached(stale, now);
        self.config
            .renditions
            .iter()
            .map(|rendition| frozen_view(frozen_for(frozen, rendition.name.as_str()), as_of))
            .min()
            .unwrap_or(as_of)
    }

    /// Lets the media clock forget the rates of moments no playlist shows any more.
    fn forget_unseen(&self, state: &mut FaultState, now: Timestamp) {
        let effects = Effects::of(&state.faults, Request::Multivariant);
        let earliest = self.earliest_view(effects.stale, &state.frozen, now);
        state.clock.forget_before(earliest);
    }

    /// The moment a cached copy shows at `now`, and its age; now itself without a cache. The
    /// latest fill is the one applying the cache made, or a scheduled one after it, which
    /// happens as its instant begins, before any change made at that instant.
    fn cached(&self, stale: Option<Stale>, now: Timestamp) -> (Moment, Option<SignedDuration>) {
        let Some(stale) = stale else {
            return (Moment::live(now), None);
        };
        let scheduled = cache_fill(self.timeline.epoch(), stale.ttl, now);
        let fill = if scheduled > stale.since.at {
            Moment::opening(scheduled)
        } else {
            stale.since
        }
        .min(Moment::live(now));
        (fill, Some(now.duration_since(fill.at)))
    }

    fn playlist_duration(&self) -> SignedDuration {
        i32::try_from(self.config.window)
            .ok()
            .and_then(|window| self.timeline.segment_duration().checked_mul(window))
            .unwrap_or(SignedDuration::MAX)
    }
}

/// The latest fill of a cache refilled every `ttl` from `epoch`: `epoch + floor((now -
/// epoch) / ttl) * ttl`. A pure function of the clock, so every replica agrees.
fn cache_fill(epoch: Timestamp, ttl: SignedDuration, now: Timestamp) -> Timestamp {
    let period = ttl.as_nanos().max(1);
    let elapsed = now.as_nanosecond() - epoch.as_nanosecond();
    let filled = elapsed.div_euclid(period) * period;
    epoch
        .as_nanosecond()
        .checked_add(filled)
        .and_then(|nanos| Timestamp::from_nanosecond(nanos).ok())
        .unwrap_or(now)
}

/// How far the faults in force put the encoder's clock off the timeline by signalled steps:
/// zero when none does, so clearing or replacing a signalled skew steps the clock back.
fn signalled_clock(faults: &[ActiveFault]) -> SignedDuration {
    faults
        .iter()
        .find_map(|active| active.fault.signalled_clock())
        .unwrap_or(SignedDuration::ZERO)
}

/// When the playlist of `rendition` froze: the earlier of a freeze of every rendition and one
/// of `rendition` alone. An empty name asks for the stream as a whole.
fn frozen_for(frozen: &Frozen, rendition: &str) -> Option<Moment> {
    frozen
        .iter()
        .filter(|(key, _)| key.as_ref().is_none_or(|name| name.as_str() == rendition))
        .map(|(_, since)| *since)
        .min()
}

/// The renditions the faults freeze: `None` for all of them.
fn frozen_keys(faults: &[ActiveFault]) -> BTreeSet<Option<Name>> {
    faults
        .iter()
        .filter_map(|active| match active.fault.freezes() {
            Freeze::No => None,
            Freeze::All => Some(None),
            Freeze::Rendition(name) => Some(Some(name.clone())),
        })
        .collect()
}

/// The answer an injected failure gives instead of the content, if it replaces it.
/// `close_mid_body` sends the content, cut short, so it is not one of them.
fn broken<T>(failure: Option<Failure>) -> Option<Answer<T>> {
    match failure? {
        Failure::Status(status) => Some(Answer::Status(status)),
        Failure::Connection(ConnectionMode::Reset) => Some(Answer::Reset),
        Failure::Connection(ConnectionMode::Hang) => Some(Answer::Hang),
        Failure::Connection(ConnectionMode::CloseMidBody) => None,
    }
}

fn cut(failure: Option<Failure>) -> bool {
    failure == Some(Failure::Connection(ConnectionMode::CloseMidBody))
}

/// Drops the released playlists whose segments may go.
fn prune(released: &mut Vec<Released>, now: Timestamp) {
    released.retain(|held| now < held.until);
}

/// The moment the playlists show: `at`, or the moment a freeze began if that is earlier.
fn frozen_view(frozen_since: Option<Moment>, at: Moment) -> Moment {
    frozen_since.map_or(at, |since| since.min(at))
}

/// Whether the request may proceed, and the query suffix its playlist URIs carry: the token
/// when it came in the query (so players that know nothing of it can follow the URIs),
/// nothing otherwise. `None` refuses the request.
fn admit(token: Option<&Token>, credentials: Credentials<'_>) -> Option<String> {
    let Some(token) = token else {
        return Some(String::new());
    };
    if credentials
        .query
        .is_some_and(|presented| token.matches(presented))
    {
        return Some(format!("?token={}", token.as_str()));
    }
    if credentials
        .bearer
        .is_some_and(|presented| token.matches(presented))
    {
        return Some(String::new());
    }
    None
}

/// `1234.ts` is segment 1234. Digits only: `+1234.ts` and `-1.ts` are not segment names.
fn segment_number(file: &str) -> Option<u64> {
    let digits = file.strip_suffix(".ts")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whole seconds, rounded down, as the HTTP `Age` header counts them (RFC 9111 section 5.1).
fn whole_seconds(duration: SignedDuration) -> u64 {
    u64::try_from(duration.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(SignedDuration::from_secs(seconds))
            .unwrap()
    }

    #[test]
    fn segment_names_are_digits_and_ts() {
        assert_eq!(segment_number("0.ts"), Some(0));
        assert_eq!(segment_number("1234.ts"), Some(1_234));
        for bad in [
            "",
            ".ts",
            "+1.ts",
            "-1.ts",
            "1.TS",
            "1.ts.ts",
            "x1.ts",
            "99999999999999999999.ts",
        ] {
            assert_eq!(segment_number(bad), None, "{bad}");
        }
    }

    #[test]
    fn ages_count_whole_seconds() {
        assert_eq!(whole_seconds(SignedDuration::from_secs(4)), 4);
        assert_eq!(whole_seconds(SignedDuration::from_millis(1_999)), 1);
        assert_eq!(whole_seconds(SignedDuration::ZERO), 0);
    }

    #[test]
    fn a_cache_fills_on_multiples_of_its_ttl_from_the_epoch() {
        let ttl = SignedDuration::from_secs(8);
        let epoch = at(100);
        assert_eq!(cache_fill(epoch, ttl, at(100)), at(100));
        assert_eq!(cache_fill(epoch, ttl, at(107)), at(100));
        assert_eq!(cache_fill(epoch, ttl, at(108)), at(108));
        assert_eq!(cache_fill(epoch, ttl, at(4_103)), at(4_100));
        // Before the epoch too: floor, not truncation towards zero.
        assert_eq!(cache_fill(epoch, ttl, at(99)), at(92));
        // Never goes back as the clock moves on.
        let mut previous = cache_fill(epoch, ttl, at(0));
        for second in 0..1_000 {
            let fill = cache_fill(epoch, ttl, at(second));
            assert!(fill >= previous && fill <= at(second), "{second}");
            previous = fill;
        }
    }

    #[test]
    fn a_query_token_is_propagated_and_a_bearer_token_is_not() {
        let token = Token::new("abc").unwrap();
        let query = Credentials {
            bearer: None,
            query: Some("abc"),
        };
        let bearer = Credentials {
            bearer: Some("abc"),
            query: None,
        };
        assert_eq!(admit(Some(&token), query), Some("?token=abc".to_owned()));
        assert_eq!(admit(Some(&token), bearer), Some(String::new()));
        assert_eq!(admit(Some(&token), Credentials::default()), None);
        assert_eq!(admit(None, Credentials::default()), Some(String::new()));
    }
}
