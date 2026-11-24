//! What the monitor judged, for people: the status of every channel and endpoint, the checks
//! behind it, its history, the observations it came from, and the live stream of changes.
//!
//! Reads only. Every use case needs `channels:read` (status is part of a channel and its
//! endpoints, which that permission already shows) and works inside the actor's tenant.

mod events;
mod reads;
mod timeline;

pub use events::{
    EventSettings, GapReplay, Resume, ResyncReason, StatusEvents, cursor_floor, cursor_time,
};
pub use reads::{
    ChannelDetail, ChannelOverview, EndpointDetail, EndpointOverview, Listed, Overview,
    StatusService, StatusSettings, Timeline, TimelineCell, TimelineResolution,
};
pub use timeline::{assign_reasons, worst_endpoint};
