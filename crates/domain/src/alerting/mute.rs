//! Mutes: a span of time during which the incidents of the channels a selector matches still
//! open, resolve and show as muted, but notify nobody. A planned maintenance window is a mute
//! made in advance. When a mute ends, the triggers it held back go out for every incident still
//! open.

use jiff::{SignedDuration, Timestamp};

use super::MuteId;
use crate::identity::{TenantId, UserId};
use crate::monitoring::{LabelSelector, Labels};
use crate::{ValidationError, ValidationErrors, Validator};

/// Why a mute was made, 1 to 500 characters after trimming: whoever sees an incident shown as
/// muted reads it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MuteReason(String);

impl MuteReason {
    pub const MAX_LEN: usize = 500;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let reason = raw.trim();
        if reason.is_empty() || reason.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "reason",
                format!("must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        if reason
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        {
            return Err(ValidationError::new(
                "reason",
                "must not contain control characters other than line breaks and tabs",
            ));
        }
        Ok(Self(reason.to_owned()))
    }

    /// A stored reason, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// When a mute holds: from `starts_at` to `ends_at`, at most [`MuteSpan::MAX_LENGTH`] long, so
/// a forgotten mute cannot silence the pager for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuteSpan {
    starts_at: Timestamp,
    ends_at: Timestamp,
}

impl MuteSpan {
    /// 31 days: a month of maintenance is a long one; past that, a mute is a disabled rule.
    pub const MAX_LENGTH: SignedDuration = SignedDuration::from_hours(31 * 24);

    /// A span that ends after it starts, after `now` (a mute that is already over mutes
    /// nothing), and within [`Self::MAX_LENGTH`].
    pub fn new(
        starts_at: Timestamp,
        ends_at: Timestamp,
        now: Timestamp,
    ) -> Result<Self, ValidationErrors> {
        let mut v = Validator::default();
        if ends_at <= starts_at {
            v.push(ValidationError::new("ends_at", "must be after starts_at"));
        } else if ends_at.duration_since(starts_at) > Self::MAX_LENGTH {
            v.push(ValidationError::new(
                "ends_at",
                "must be at most 31 days after starts_at",
            ));
        }
        if ends_at <= now {
            v.push(ValidationError::new("ends_at", "must be in the future"));
        }
        v.finish(|| Some(Self { starts_at, ends_at }))
    }

    /// A stored span, trusted as it passed [`Self::new`]. Only repositories call this.
    pub fn restore(starts_at: Timestamp, ends_at: Timestamp) -> Self {
        Self { starts_at, ends_at }
    }

    pub fn starts_at(&self) -> Timestamp {
        self.starts_at
    }

    pub fn ends_at(&self) -> Timestamp {
        self.ends_at
    }

    /// `[starts_at, ends_at)`.
    pub fn contains(&self, at: Timestamp) -> bool {
        self.starts_at <= at && at < self.ends_at
    }
}

/// Everything needed to create a mute.
#[derive(Debug, Clone)]
pub struct NewMute {
    pub id: MuteId,
    pub tenant_id: TenantId,
    pub selector: LabelSelector,
    pub span: MuteSpan,
    pub reason: MuteReason,
    pub created_by: Option<UserId>,
    pub now: Timestamp,
}

/// The fields a mute update may change. `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct MuteChanges {
    pub selector: Option<LabelSelector>,
    pub span: Option<MuteSpan>,
    pub reason: Option<MuteReason>,
}

/// A mute as a repository stored it, for [`Mute::restore`].
#[derive(Debug, Clone)]
pub struct StoredMute {
    pub id: MuteId,
    pub tenant_id: TenantId,
    pub selector: LabelSelector,
    pub span: MuteSpan,
    pub reason: MuteReason,
    pub created_by: Option<UserId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mute {
    id: MuteId,
    tenant_id: TenantId,
    selector: LabelSelector,
    span: MuteSpan,
    reason: MuteReason,
    created_by: Option<UserId>,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl Mute {
    pub fn new(new: NewMute) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            selector: new.selector,
            span: new.span,
            reason: new.reason,
            created_by: new.created_by,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored mute. Only repositories call this.
    pub fn restore(stored: StoredMute) -> Self {
        Self {
            id: stored.id,
            tenant_id: stored.tenant_id,
            selector: stored.selector,
            span: stored.span,
            reason: stored.reason,
            created_by: stored.created_by,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            version: stored.version,
        }
    }

    /// The mute after `changes`, one version later, or `None` when nothing would change.
    pub fn apply(&self, changes: MuteChanges, now: Timestamp) -> Option<Self> {
        let mut next = self.clone();
        if let Some(selector) = changes.selector {
            next.selector = selector;
        }
        if let Some(span) = changes.span {
            next.span = span;
        }
        if let Some(reason) = changes.reason {
            next.reason = reason;
        }
        (next != *self).then(|| {
            next.updated_at = now;
            next.version = self.version + 1;
            next
        })
    }

    /// Whether the mute holds a channel with these labels at `at`.
    pub fn covers(&self, labels: &Labels, at: Timestamp) -> bool {
        self.span.contains(at) && labels.matches(&self.selector)
    }

    pub fn id(&self) -> MuteId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn selector(&self) -> &LabelSelector {
        &self.selector
    }

    pub fn span(&self) -> MuteSpan {
        self.span
    }

    pub fn reason(&self) -> &MuteReason {
        &self.reason
    }

    pub fn created_by(&self) -> Option<UserId> {
        self.created_by
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    pub fn version(&self) -> i64 {
        self.version
    }
}

/// Whether any of `mutes` holds a channel with these labels at `at`.
pub fn muted(mutes: &[Mute], labels: &Labels, at: Timestamp) -> bool {
    mutes.iter().any(|mute| mute.covers(labels, at))
}

/// The next instant after `at` at which whether a channel with these labels is muted may
/// change: the nearest start or end of a mute that matches it. The alerts loop keeps it as a
/// due time, so a mute's end sends what it held back without waiting for a status change.
pub fn next_mute_change(mutes: &[Mute], labels: &Labels, at: Timestamp) -> Option<Timestamp> {
    mutes
        .iter()
        .filter(|mute| labels.matches(&mute.selector))
        .flat_map(|mute| [mute.span.starts_at, mute.span.ends_at])
        .filter(|instant| *instant > at)
        .min()
}
