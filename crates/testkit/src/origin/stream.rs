//! One stream at run time: its configuration, its timeline and the faults in force. Requests
//! are answered here as plain data; `server` turns the answers into HTTP.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use super::config::{Name, StreamConfig};
use super::faults::{ActiveFault, Effects, Fault, FaultError, Request, Token};
use super::playlists::{
    MediaInputs, Window, media_playlist, multivariant_playlist, published, unpublished,
};
use super::timeline::{Discontinuities, Timeline};

/// What the control API reports about a stream.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamStatus {
    pub stream: String,
    /// The origin's clock when the status was taken.
    pub now: Timestamp,
    pub target_duration: u64,
    /// The newest media sequence number a fresh playlist lists; `None` before the first
    /// segment completes.
    pub newest_sequence: Option<u64>,
    /// When a stall or an end of stream froze the playlists.
    pub frozen_since: Option<Timestamp>,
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
    /// Seconds a stale copy is behind, for the `Age` header.
    pub(crate) age: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentPlan {
    /// Timeline index of the segment to serve.
    pub(crate) index: u64,
    pub(crate) delay: Option<SignedDuration>,
}

#[derive(Debug)]
pub(crate) struct StreamRuntime {
    config: StreamConfig,
    timeline: Timeline,
    state: Mutex<FaultState>,
}

#[derive(Debug)]
struct FaultState {
    faults: Vec<ActiveFault>,
    frozen_since: Option<Timestamp>,
    discontinuities: Discontinuities,
    /// Media playlist requests per rendition since the stale-cache fault was applied.
    stale_requests: HashMap<String, u64>,
}

impl StreamRuntime {
    /// `None` when the configuration has no valid timeline; validated configurations do.
    pub(crate) fn new(config: StreamConfig, loop_length: Option<u64>) -> Option<Self> {
        let timeline = config.timeline()?;
        Some(Self {
            config,
            timeline,
            state: Mutex::new(FaultState {
                faults: Vec::new(),
                frozen_since: None,
                discontinuities: Discontinuities::new(loop_length),
                stale_requests: HashMap::new(),
            }),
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
        if let Some(status) = effects.status {
            return Answer::Status(status);
        }
        let playlist = multivariant_playlist(&self.config, &effects.dropped, &query);
        Answer::Serve(PlaylistBody {
            text: playlist.render(),
            age: None,
        })
    }

    pub(crate) fn media(
        &self,
        rendition: &str,
        now: Timestamp,
        credentials: Credentials<'_>,
    ) -> Answer<PlaylistBody> {
        let mut guard = self.lock();
        let FaultState {
            faults,
            frozen_since,
            discontinuities,
            stale_requests,
        } = &mut *guard;
        let effects = Effects::of(faults, Request::Media(rendition));
        let Some(query) = admit(effects.token, credentials) else {
            return Answer::Forbidden;
        };
        if self.config.rendition(rendition).is_none() {
            return Answer::NotFound("no such rendition");
        }
        if let Some(status) = effects.status {
            return Answer::Status(status);
        }
        let mut at = frozen_view(*frozen_since, now);
        let mut age = None;
        if let Some(stale) = effects.stale {
            let count = stale_requests.entry(rendition.to_owned()).or_insert(0);
            *count = count.saturating_add(1);
            if count.is_multiple_of(u64::from(stale.every))
                && let Some(behind) = self.segments(stale.behind)
                && let Ok(earlier) = at.checked_sub(behind)
            {
                at = earlier;
                age = Some(whole_seconds_up(behind));
            }
        }
        let Some(window) = Window::at(
            &self.timeline,
            self.config.window,
            at,
            effects.sequence_offset,
        ) else {
            return Answer::NotFound("the stream has not started");
        };
        let playlist = media_playlist(&MediaInputs {
            timeline: &self.timeline,
            window,
            end_list: effects.end_list,
            sequence_offset: effects.sequence_offset,
            pdt_skew: effects.pdt_skew,
            discontinuities,
            query: &query,
        });
        Answer::Serve(PlaylistBody {
            text: playlist.render(),
            age,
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
        if let Some(status) = effects.status {
            return Answer::Status(status);
        }
        let Some(sequence) = segment_number(file) else {
            return Answer::NotFound("not a segment name");
        };
        let at = frozen_view(state.frozen_since, now);
        let window = Window::at(
            &self.timeline,
            self.config.window,
            at,
            effects.sequence_offset,
        );
        let index = unpublished(sequence, effects.sequence_offset);
        match (window, index) {
            (Some(window), Some(index))
                if (window.oldest_available(self.config.window)..=window.newest)
                    .contains(&index) =>
            {
                Answer::Serve(SegmentPlan {
                    index,
                    delay: effects.delay,
                })
            }
            (Some(_) | None, Some(_) | None) => {
                Answer::NotFound("the segment is outside the window")
            }
        }
    }

    pub(crate) fn apply(&self, fault: Fault, now: Timestamp) -> Result<StreamStatus, FaultError> {
        fault.validate(&self.config)?;
        let mut state = self.lock();
        let replaced = fault.slot();
        let others = || {
            state
                .faults
                .iter()
                .filter(|active| active.fault.slot() != replaced)
        };
        if let Fault::DropRendition { rendition } = &fault {
            let mut dropped: HashSet<&Name> = others()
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
        if let Fault::SequenceJump { by } = &fault {
            let at = frozen_view(state.frozen_since, now);
            let first = self.timeline.newest(at).map_or(0, |newest| {
                newest.saturating_sub(u64::from(self.config.window) - 1)
            });
            if published(first, *by).is_none() {
                return Err(FaultError::Invalid(format!(
                    "a jump of {by} would number segment {first} below zero"
                )));
            }
        }

        state
            .faults
            .retain(|active| active.fault.slot() != replaced);
        if fault.freezes() && state.frozen_since.is_none() {
            state.frozen_since = Some(now);
        }
        if let Fault::StaleCache { .. } = fault {
            state.stale_requests.clear();
        }
        tracing::info!(stream = %self.config.name, fault = fault.kind(), "fault applied");
        state.faults.push(ActiveFault {
            fault,
            applied_at: now,
        });
        Ok(self.status_of(&state, now))
    }

    /// Clears every fault. A frozen stream resumes at the wall-clock window, with a
    /// discontinuity before the first segment the freeze held back.
    pub(crate) fn clear(&self, now: Timestamp) -> StreamStatus {
        let mut state = self.lock();
        if let Some(since) = state.frozen_since.take() {
            let seam = self.timeline.completed(since);
            if seam > 0 {
                state.discontinuities.mark(seam);
            }
        }
        state.faults.clear();
        state.stale_requests.clear();
        if let Some(window) = Window::at(&self.timeline, self.config.window, now, 0) {
            // A stale copy is at most a window behind, so no playlist served from now on
            // starts before this; the seams before it can become a count.
            let horizon = window.first.saturating_sub(u64::from(self.config.window));
            state.discontinuities.retire_before(horizon);
        }
        tracing::info!(stream = %self.config.name, "faults cleared");
        self.status_of(&state, now)
    }

    pub(crate) fn status(&self, now: Timestamp) -> StreamStatus {
        let state = self.lock();
        self.status_of(&state, now)
    }

    fn status_of(&self, state: &FaultState, now: Timestamp) -> StreamStatus {
        let effects = Effects::of(&state.faults, Request::Multivariant);
        let at = frozen_view(state.frozen_since, now);
        StreamStatus {
            stream: self.config.name.to_string(),
            now,
            target_duration: self.timeline.target_duration(),
            newest_sequence: self
                .timeline
                .newest(at)
                .and_then(|newest| published(newest, effects.sequence_offset)),
            frozen_since: state.frozen_since,
            faults: state.faults.clone(),
        }
    }

    /// `count` segment durations.
    fn segments(&self, count: u32) -> Option<SignedDuration> {
        self.timeline
            .segment_duration()
            .checked_mul(i32::try_from(count).ok()?)
    }
}

/// The instant the playlists show: now, or the moment a freeze began.
fn frozen_view(frozen_since: Option<Timestamp>, now: Timestamp) -> Timestamp {
    frozen_since.map_or(now, |since| since.min(now))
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

fn whole_seconds_up(duration: SignedDuration) -> u64 {
    let seconds = duration.as_secs() + i64::from(duration.subsec_nanos() > 0);
    u64::try_from(seconds).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn ages_round_up_to_whole_seconds() {
        assert_eq!(whole_seconds_up(SignedDuration::from_secs(4)), 4);
        assert_eq!(whole_seconds_up(SignedDuration::from_millis(1_500)), 2);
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
