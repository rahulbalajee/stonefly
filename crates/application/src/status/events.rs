//! The live status events (ADR 0017): who may follow them, and how a client that lost its
//! connection catches up.
//!
//! The fan-out itself (one listening connection per process, a bounded buffer per follower)
//! is the transport's; this module holds the rules it applies.
//!
//! Event ids are the status changes' UUIDv7 ids, and a resume replays the changes recorded
//! from shortly before the client's last id. Shortly before, because an id is taken before
//! its transaction commits: a change can commit after one with a later id has already been
//! sent. So a resume may repeat changes the client has, never skip one, and every event
//! carries the current status of its endpoint and channel, which makes a repeat harmless.

use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use stonefly_domain::identity::{Actor, Permission, TenantId};
use uuid::Uuid;

use crate::AppError;
use crate::ports::{Clock, FeedEvent, FeedScope, StatusFeed, StatusListener};

/// How far a resume reaches back, and when it gives up and asks the client to reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventSettings {
    /// How long before a client's last event id a resume starts: longer than the time between
    /// a change taking its id and its transaction committing, plus the clock difference
    /// between the replicas that take ids. A resume repeats the changes of this window.
    pub lookback: SignedDuration,
    /// A last event id older than this is not replayed: the client reloads instead.
    pub max_resume_age: SignedDuration,
    /// The most endpoints and channels with changes after the last event one resume
    /// replays; more and the client reloads instead. Above a tenant's endpoint count at the
    /// planned scale (2,000), so an incident that flips them all is replayed, not reloaded.
    pub max_replay: u32,
    /// The most endpoints and channels with changes replayed to every follower after the
    /// listening connection was lost; more and every follower reloads instead.
    pub max_gap_replay: u32,
}

impl Default for EventSettings {
    fn default() -> Self {
        Self {
            lookback: SignedDuration::from_mins(1),
            max_resume_age: SignedDuration::from_mins(15),
            max_replay: 2_500,
            max_gap_replay: 5_000,
        }
    }
}

/// Why a client must reload what it shows instead of catching up from its last event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResyncReason {
    /// The last event id is not one this API issued.
    UnknownEventId,
    /// The last event is older than a resume reaches.
    TooOld,
    /// More changes happened since than a resume replays.
    TooMany,
    /// The server lost its own view of the changes for a while and cannot replay them all.
    ServerGap,
}

impl ResyncReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownEventId => "unknown_event_id",
            Self::TooOld => "too_old",
            Self::TooMany => "too_many",
            Self::ServerGap => "server_gap",
        }
    }
}

/// How a new follower starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resume {
    /// No last event: live from now.
    Fresh,
    /// The newest change of each endpoint and channel since shortly before the last event,
    /// oldest first, the last event itself left out. Some may repeat events the client has.
    Replay(Vec<FeedEvent>),
    /// The client must reload.
    Resync(ResyncReason),
}

/// What the listener missed while it was away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GapReplay {
    Replay(Vec<FeedEvent>),
    /// Too long ago or too many: every follower must reload.
    Resync,
}

/// The time a UUIDv7 was taken at, to the millisecond; `None` for any other id.
pub fn cursor_time(id: Uuid) -> Option<Timestamp> {
    if id.get_version() != Some(uuid::Version::SortRand) {
        return None;
    }
    let (seconds, nanos) = id.get_timestamp()?.to_unix();
    Timestamp::new(i64::try_from(seconds).ok()?, i32::try_from(nanos).ok()?).ok()
}

/// The smallest UUIDv7 of the millisecond `at` falls in: every id taken at or after `at` is
/// at least this. Doubles as a cursor for "now" when there is no change to name.
pub fn cursor_floor(at: Timestamp) -> Uuid {
    let millis = u64::try_from(at.as_millisecond()).unwrap_or(0);
    uuid::Builder::from_unix_timestamp_millis(millis, &[0; 10]).into_uuid()
}

pub struct StatusEvents {
    feed: Arc<dyn StatusFeed>,
    clock: Arc<dyn Clock>,
    settings: EventSettings,
}

impl std::fmt::Debug for StatusEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusEvents")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl StatusEvents {
    pub fn new(feed: Arc<dyn StatusFeed>, clock: Arc<dyn Clock>, settings: EventSettings) -> Self {
        Self {
            feed,
            clock,
            settings,
        }
    }

    pub fn settings(&self) -> EventSettings {
        self.settings
    }

    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// The tenant whose changes the actor may follow.
    pub fn follower(&self, actor: &Actor) -> Result<TenantId, AppError> {
        actor.require(Permission::ChannelsRead)?;
        Ok(actor.tenant())
    }

    /// A cursor for this moment: resuming from it replays what committed from shortly before
    /// it on. Sent with events that carry no change of their own.
    pub fn cursor(&self) -> Uuid {
        cursor_floor(self.clock.now())
    }

    /// How a follower of `tenant` that last saw `last_event_id` catches up. Call it after the
    /// follower is subscribed to live changes, so nothing falls between the replay and them.
    pub async fn resume(
        &self,
        tenant: TenantId,
        last_event_id: Option<&str>,
    ) -> Result<Resume, AppError> {
        let Some(raw) = last_event_id.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok(Resume::Fresh);
        };
        let Some((id, at)) = Uuid::try_parse(raw)
            .ok()
            .and_then(|id| cursor_time(id).map(|at| (id, at)))
        else {
            return Ok(Resume::Resync(ResyncReason::UnknownEventId));
        };
        let now = self.clock.now();
        if now.duration_since(at) > self.settings.max_resume_age {
            return Ok(Resume::Resync(ResyncReason::TooOld));
        }
        let from = cursor_floor(at.checked_sub(self.settings.lookback).unwrap_or(at));
        // Only the newest change of each endpoint and channel is read: each carries the
        // status now, so the ones before it add nothing, and an incident that flips
        // endpoints many times replays as one event each. Only those after the last event
        // count toward the limit: the ones of the lookback before it are read in case one
        // committed late, and are mostly repeats. They are bounded by the same limit, so a
        // read that fills both cannot tell what it left out, and asks for a reload.
        let max = usize::try_from(self.settings.max_replay).unwrap_or(usize::MAX);
        let limit = self.settings.max_replay.saturating_mul(2).saturating_add(2);
        let mut events = self
            .feed
            .events_since(FeedScope::Tenant(tenant), from, limit)
            .await?;
        let filled = events.len() >= usize::try_from(limit).unwrap_or(usize::MAX);
        events.retain(|event| event.id() != id);
        let after = events.iter().filter(|event| event.id() > id).count();
        if filled || after > max {
            return Ok(Resume::Resync(ResyncReason::TooMany));
        }
        Ok(Resume::Replay(events))
    }

    /// Opens a listening connection for the fan-out.
    pub async fn listen(&self) -> Result<Box<dyn StatusListener>, AppError> {
        Ok(self.feed.listen().await?)
    }

    /// The changes announced with these ids, as events.
    pub async fn fetch(&self, ids: &[Uuid]) -> Result<Vec<FeedEvent>, AppError> {
        Ok(self.feed.events(ids).await?)
    }

    /// What the listener may have missed of the `followed` tenants' changes, when it last
    /// knew itself to be up to date at `up_to_date_at`: the newest change of each endpoint and
    /// channel from shortly before then on. Only the followed tenants' are read and counted
    /// toward the limit, so a busy tenant nobody follows on this process neither weighs on the
    /// read nor sends the others into a reload.
    pub async fn missed_since(
        &self,
        up_to_date_at: Timestamp,
        followed: &[TenantId],
    ) -> Result<GapReplay, AppError> {
        let now = self.clock.now();
        if now.duration_since(up_to_date_at) > self.settings.max_resume_age {
            return Ok(GapReplay::Resync);
        }
        if followed.is_empty() {
            return Ok(GapReplay::Replay(Vec::new()));
        }
        let from = cursor_floor(
            up_to_date_at
                .checked_sub(self.settings.lookback)
                .unwrap_or(up_to_date_at),
        );
        let limit = self.settings.max_gap_replay;
        let events = self
            .feed
            .events_since(FeedScope::Tenants(followed), from, limit.saturating_add(1))
            .await?;
        if events.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
            return Ok(GapReplay::Resync);
        }
        Ok(GapReplay::Replay(events))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    #[test]
    fn a_cursor_names_its_millisecond_and_orders_before_every_later_id() {
        let at = Timestamp::constant(1_800_000_000, 123_456_789);
        let floor = cursor_floor(at);
        assert_eq!(
            cursor_time(floor),
            Some(Timestamp::constant(1_800_000_000, 123_000_000))
        );
        let later =
            uuid::Builder::from_unix_timestamp_millis(1_800_000_000_123, &[0xff; 10]).into_uuid();
        assert!(later > floor);
        let earlier =
            uuid::Builder::from_unix_timestamp_millis(1_800_000_000_122, &[0xff; 10]).into_uuid();
        assert!(earlier < floor);
    }

    #[test]
    fn only_a_uuidv7_carries_a_time() {
        assert_eq!(cursor_time(Uuid::from_u128(7)), None);
        // A version 4 id: random, no time in it.
        assert_eq!(
            cursor_time(Uuid::from_u128(0x0193_0000_0000_4000_8000_0000_0000_0001)),
            None
        );
        assert!(cursor_time(Uuid::now_v7()).is_some());
    }

    #[test]
    fn a_time_before_the_epoch_floors_at_the_epoch() {
        let floor = cursor_floor(Timestamp::constant(-5, 0));
        assert_eq!(cursor_time(floor), Some(Timestamp::UNIX_EPOCH));
    }
}
