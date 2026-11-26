//! The pure part of a probe session: when each playlist is read next, which renditions are
//! read, and which segments are sampled. No I/O and no clock of its own: `now` comes in, so
//! every rule here is tested without a network or a timer.
//!
//! **Reloads.** Each playlist runs on its own schedule, as RFC 8216 section 6.3.4 asks of a
//! client: read again one of its own target durations after its previous read started when
//! that read changed it, half of one when it did not or the read failed. Nothing waits for
//! another playlist, so one that answers slowly, or states a long target duration (some
//! packagers give subtitles `EXT-X-TARGETDURATION:600`), delays no other rendition's reads.
//! The ladder is read at the start and every 30 s while it reads well, and while it fails as
//! often as the quickest rendition is reread unchanged.
//!
//! For scheduling, a target duration is held within [`MIN_TARGET`] and [`MAX_TARGET`]: a
//! broken playlist stating zero or a fraction of a second must not make the agent read it
//! many times a second, and one stating ten minutes is still read at least twice a minute, so
//! a playlist that fails or stalls is seen within the checks' failure span (15 s) instead of
//! minutes later. Playlists that keep to the specification state whole seconds, and live ones
//! 1 to 10, so the bounds change nothing for them.
//!
//! **Renditions.** `all` reads every key the ladder lists, keyed as the checks key them. `top
//! and bottom` reads the highest and lowest bandwidth; when one of them fails it widens to the
//! whole ladder, because the checks never call an endpoint down while the ladder lists
//! renditions nobody read (ADR 0012), and narrows again once the latest read of every
//! rendition succeeded.
//!
//! **Samples.** Chosen as each read completes. `lowest every` downloads the newest segment of
//! the lowest rendition at that interval; `each rendition every` the newest of each rendition
//! at that interval, staggered across the ladder; `every new segment` each segment the first
//! time a read lists it.

use std::collections::HashMap;
use std::time::Duration;

use stonefly_domain::probe::RenditionKey;
use stonefly_infra_http::Redaction;
use stonefly_infra_media::{LadderEntry, LadderView, RenditionView, SegmentLink};
use stonefly_protocol::{RenditionSelection, Sampling};
use tokio::time::Instant;
use url::Url;

/// The shortest target duration a playlist is scheduled by: RFC 8216 states it in whole
/// seconds, so only a broken playlist states less.
pub(crate) const MIN_TARGET: Duration = Duration::from_secs(1);

/// The longest target duration a playlist is scheduled by: the ladder's own reread interval,
/// so no playlist is read less often than the ladder, and a failing one is retried every 15 s.
pub(crate) const MAX_TARGET: Duration = Duration::from_secs(30);

/// The numbers a plan runs by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlanSettings {
    /// How often the ladder is read again while it reads well.
    pub(crate) ladder_every: Duration,
    /// The target duration assumed until a playlist states its own.
    pub(crate) default_target: Duration,
    /// The most new segments one read samples under `every new segment`, so a session that
    /// missed reads does not download a whole window at once.
    pub(crate) max_new_segments: usize,
}

/// What the session knows the URL to be.
#[derive(Clone)]
enum Mode {
    /// Nothing read yet.
    Unknown,
    /// A ladder, served from `base` (after redirects), which its URIs are relative to.
    Ladder {
        base: Url,
        entries: Vec<LadderEntry>,
    },
    /// The URL is a rendition's own playlist: the stream has one rendition and no ladder.
    /// `ladder_seen` while the latest answer of the URL that could be parsed was a
    /// multivariant playlist (see [`Plan::ladder_at_direct_url`]).
    Direct {
        key: RenditionKey,
        ladder_seen: bool,
    },
}

impl std::fmt::Debug for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => f.write_str("Unknown"),
            Self::Ladder { base, entries } => f
                .debug_struct("Ladder")
                .field("base", &Shown(base))
                .field("entries", entries)
                .finish(),
            Self::Direct { key, ladder_seen } => f
                .debug_struct("Direct")
                .field("key", key)
                .field("ladder_seen", ladder_seen)
                .finish(),
        }
    }
}

/// A URL as the plan's `Debug` output shows it: redacted as records are, since what the plan
/// holds (the ladder's URL, each rendition's) carries the stream's tokens.
struct Shown<'a>(&'a Url);

impl std::fmt::Debug for Shown<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(Redaction::new().url(self.0).as_str(), f)
    }
}

#[derive(Debug, Clone, Default)]
struct RenditionState {
    /// A digest of the body of the last successful read, to tell a changed playlist.
    last_body: Option<u64>,
    /// The target duration its last successful read stated, held within the bounds.
    target: Option<Duration>,
    /// When it is read next; `None` reads it at once.
    next_read: Option<Instant>,
    in_flight: bool,
    /// Whether its latest read succeeded, `None` until read (or since the plan narrowed).
    ok: Option<bool>,
    next_sample: Option<Instant>,
    /// The newest sequence number listed when samples were last chosen.
    last_listed: Option<u64>,
}

/// One rendition the session reads.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) key: RenditionKey,
    pub(crate) url: Url,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("key", &self.key)
            .field("url", &Shown(&self.url))
            .finish()
    }
}

/// A playlist to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Playlist {
    /// The endpoint's URL, read as a ladder (or, before the first read, as whatever it is).
    Ladder,
    Rendition(Target),
    /// A rendition the ladder lists at a URI that does not resolve against the ladder's URL:
    /// nothing can be requested, so each time it falls due it is reported as an invalid read.
    /// Left out, it would stay listed and never read, and the checks never call an endpoint
    /// down while its ladder lists renditions nobody read (ADR 0012), nor does `top and
    /// bottom` narrow again while one has no successful read.
    Unresolvable(RenditionKey),
}

/// One rendition read, as the plan needs it.
#[derive(Clone)]
pub(crate) struct RoundRead {
    pub(crate) key: RenditionKey,
    /// Where the read was served from, after redirects: the base of its segments' URIs.
    pub(crate) url: Url,
    /// The view and a digest of the body, when the read succeeded.
    pub(crate) read: Option<(RenditionView, u64)>,
}

impl std::fmt::Debug for RoundRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoundRead")
            .field("key", &self.key)
            .field("url", &Shown(&self.url))
            .field("read", &self.read)
            .finish()
    }
}

/// A segment to download.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SampleOrder {
    pub(crate) key: RenditionKey,
    /// The URL the playlist that lists it was served from (after redirects), which its URI
    /// is relative to.
    pub(crate) playlist: Url,
    pub(crate) segment: SegmentLink,
}

impl std::fmt::Debug for SampleOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SampleOrder")
            .field("key", &self.key)
            .field("playlist", &Shown(&self.playlist))
            .field("segment", &self.segment)
            .finish()
    }
}

#[derive(Debug)]
pub(crate) struct Plan {
    selection: RenditionSelection,
    sampling: Sampling,
    settings: PlanSettings,
    mode: Mode,
    widened: bool,
    /// When the ladder is read next; `None` reads it at once.
    ladder_next: Option<Instant>,
    ladder_in_flight: bool,
    renditions: HashMap<RenditionKey, RenditionState>,
    lowest_next_sample: Option<Instant>,
}

impl Plan {
    pub(crate) fn new(
        selection: RenditionSelection,
        sampling: Sampling,
        settings: PlanSettings,
    ) -> Self {
        Self {
            selection,
            sampling,
            settings,
            mode: Mode::Unknown,
            widened: false,
            ladder_next: None,
            ladder_in_flight: false,
            renditions: HashMap::new(),
            lowest_next_sample: None,
        }
    }

    /// Whether the session reads every rendition of the ladder because a selected one failed.
    #[cfg(test)]
    pub(crate) fn widened(&self) -> bool {
        self.widened
    }

    /// Whether nothing has told the session yet what its URL is.
    pub(crate) fn is_unknown(&self) -> bool {
        matches!(self.mode, Mode::Unknown)
    }

    /// The playlists due at `now` and not being read, which the caller now reads: the ladder
    /// first, then the renditions in ladder order. `url` is the endpoint's URL, which a direct
    /// playlist is read at.
    pub(crate) fn due(&mut self, now: Instant, url: &Url) -> Vec<Playlist> {
        let mut due = Vec::new();
        if self.ladder_due(now) {
            self.ladder_in_flight = true;
            due.push(Playlist::Ladder);
        }
        // Every key `next_wake` counts must be able to fall due here, or a session would wake
        // for it at once, find nothing due, and wake again without end.
        for playlist in self.playlists(url) {
            let key = match &playlist {
                Ok(target) => target.key.clone(),
                Err(key) => key.clone(),
            };
            let state = self.renditions.entry(key).or_default();
            if !state.in_flight && state.next_read.is_none_or(|at| at <= now) {
                state.in_flight = true;
                due.push(match playlist {
                    Ok(target) => Playlist::Rendition(target),
                    Err(key) => Playlist::Unresolvable(key),
                });
            }
        }
        due
    }

    /// When the next playlist falls due, `now` when one is due already, `None` while every
    /// one is being read (or there is none).
    pub(crate) fn next_wake(&self, now: Instant) -> Option<Instant> {
        let ladder = self
            .ladder_schedulable()
            .then(|| self.ladder_next.unwrap_or(now));
        let renditions =
            self.target_keys()
                .into_iter()
                .filter_map(|key| match self.renditions.get(&key) {
                    None => Some(now),
                    Some(state) if state.in_flight => None,
                    Some(state) => Some(state.next_read.unwrap_or(now)),
                });
        ladder.into_iter().chain(renditions).min()
    }

    fn ladder_schedulable(&self) -> bool {
        !self.ladder_in_flight && !matches!(self.mode, Mode::Direct { .. })
    }

    fn ladder_due(&self, now: Instant) -> bool {
        self.ladder_schedulable() && self.ladder_next.is_none_or(|at| at <= now)
    }

    /// The target duration a playlist's requests are paced and budgeted by: its own, else
    /// the quickest rendition's for the ladder, else the default.
    pub(crate) fn pace(&self, playlist: &Playlist) -> Duration {
        let key = match playlist {
            Playlist::Ladder => return self.quickest(),
            Playlist::Rendition(target) => &target.key,
            Playlist::Unresolvable(key) => key,
        };
        self.renditions
            .get(key)
            .and_then(|state| state.target)
            .unwrap_or(self.settings.default_target)
    }

    /// How long the reads started together may wait for each other before what they read is
    /// reported: half the shortest target duration among them, so a playlist that answers
    /// slowly holds the others' reports back by at most that, and a round is reported before
    /// its quickest playlist is read again.
    pub(crate) fn round_wait(&self, playlists: &[Playlist]) -> Duration {
        playlists
            .iter()
            .map(|playlist| self.pace(playlist))
            .min()
            .unwrap_or(self.settings.default_target)
            / 2
    }

    /// The shortest target duration of the renditions read so far, else the default.
    fn quickest(&self) -> Duration {
        self.renditions
            .values()
            .filter_map(|state| state.target)
            .min()
            .unwrap_or(self.settings.default_target)
    }

    /// The URL read as a ladder.
    pub(crate) fn ladder_read(&mut self, started: Instant, base: &Url, view: &LadderView) {
        self.ladder_in_flight = false;
        self.ladder_next = Some(started + self.settings.ladder_every);
        // A rendition the ladder no longer lists is no longer read; the checks see it gone.
        self.renditions
            .retain(|key, _| view.renditions.iter().any(|entry| entry.key == *key));
        self.mode = Mode::Ladder {
            base: base.clone(),
            entries: view.renditions.clone(),
        };
    }

    /// The ladder read failed: read it again as soon as the quickest rendition is reread
    /// unchanged, so a failing ladder is judged as quickly as a failing rendition.
    pub(crate) fn ladder_failed(&mut self, started: Instant) {
        self.ladder_in_flight = false;
        self.ladder_next = Some(started + self.quickest() / 2);
    }

    /// The URL turned out to be a rendition's own playlist; the read that showed it is that
    /// rendition's first, which the caller records.
    pub(crate) fn became_direct(&mut self, key: RenditionKey) {
        self.ladder_in_flight = false;
        self.renditions.entry(key.clone()).or_default().in_flight = true;
        self.mode = Mode::Direct {
            key,
            ladder_seen: false,
        };
    }

    /// The URL, read as the direct playlist `key`, answered with a multivariant playlist `view`
    /// served from `base`. A URL first read as a media playlist can still be a ladder (a
    /// packager building its ladder, a failover origin), and read as a media playlist for
    /// good it would fail every read once its ladder is served. At the second such answer in
    /// a row the plan reads it as the ladder from now on, and the read is the ladder's:
    /// `true`. The first alone is a failed read of `key`, which the caller records: one failed
    /// read never warns, and a stream of one rendition whose origin once serves a ladder stays
    /// direct (as a ladder, every media playlist it then serves would be a failed ladder
    /// read). A media playlist breaks the row; a failed read shows neither and leaves it.
    /// `false` in any other mode.
    pub(crate) fn ladder_at_direct_url(
        &mut self,
        started: Instant,
        key: &RenditionKey,
        base: &Url,
        view: &LadderView,
    ) -> bool {
        let Mode::Direct {
            key: direct,
            ladder_seen,
        } = &mut self.mode
        else {
            return false;
        };
        if direct != key {
            return false;
        }
        if !*ladder_seen {
            *ladder_seen = true;
            return false;
        }
        tracing::info!("the endpoint's URL serves a ladder now: reading it as one");
        // Its state was the media playlist's, in flight for the read that showed the ladder.
        self.renditions.remove(key);
        self.ladder_read(started, base, view);
        true
    }

    /// A rendition whose URI does not resolve fell due: nothing was requested, and it counts
    /// as a read started at `started` that failed.
    pub(crate) fn unresolvable(&mut self, started: Instant, key: &RenditionKey) {
        self.record(started, key, None);
    }

    /// Records one rendition read that started at `started`: whether it changed, its target
    /// duration, when it is read next, and whether a `top and bottom` session widens or
    /// narrows. A read of a rendition no longer read (the ladder dropped it, or the session
    /// narrowed while it was in flight) only frees it.
    pub(crate) fn rendition_read(&mut self, started: Instant, read: &RoundRead) {
        let view = read.read.as_ref().map(|(view, digest)| (view, *digest));
        self.record(started, &read.key, view);
    }

    fn record(
        &mut self,
        started: Instant,
        key: &RenditionKey,
        read: Option<(&RenditionView, u64)>,
    ) {
        let listed = self.ladder_order().contains(key);
        if !listed {
            self.renditions.remove(key);
            return;
        }
        let default = self.settings.default_target;
        let state = self.renditions.entry(key.clone()).or_default();
        state.in_flight = false;
        let changed = match read {
            Some((view, digest)) => {
                let changed = state.last_body != Some(digest);
                state.last_body = Some(digest);
                if let Ok(stated) = Duration::try_from(view.snapshot.target_duration) {
                    state.target = Some(stated.clamp(MIN_TARGET, MAX_TARGET));
                }
                changed
            }
            None => false,
        };
        state.ok = Some(read.is_some());
        let target = state.target.unwrap_or(default);
        state.next_read = Some(started + if changed { target } else { target / 2 });
        if read.is_some()
            && let Mode::Direct { ladder_seen, .. } = &mut self.mode
        {
            // A media playlist again: the ladder it answered with before was a one-off.
            *ladder_seen = false;
        }
        self.widen_or_narrow(read.is_some());
    }

    fn widen_or_narrow(&mut self, ok: bool) {
        if self.selection != RenditionSelection::TopAndBottom {
            return;
        }
        let Mode::Ladder { entries, .. } = &self.mode else {
            return;
        };
        if !self.widened && !ok {
            tracing::info!(
                "a selected rendition failed: reading the whole ladder until all recover"
            );
            self.widened = true;
        } else if self.widened
            && ok
            && entries.iter().all(|entry| {
                self.renditions
                    .get(&entry.key)
                    .is_some_and(|state| state.ok == Some(true))
            })
        {
            tracing::info!("every rendition reads again: back to the top and bottom ones");
            self.widened = false;
            // How the others did is forgotten, so a later widening reads each of them again
            // before narrowing.
            let selected = self.target_keys();
            for (key, state) in &mut self.renditions {
                if !selected.contains(key) {
                    state.ok = None;
                }
            }
        }
    }

    /// The renditions the session reads, in ladder order, each with the URL its URI resolves
    /// to against the ladder's, or its key when the URI does not resolve. `url` is the
    /// endpoint's URL, which a direct playlist is read at.
    fn playlists(&self, url: &Url) -> Vec<Result<Target, RenditionKey>> {
        match &self.mode {
            Mode::Unknown => Vec::new(),
            Mode::Direct { key, .. } => vec![Ok(Target {
                key: key.clone(),
                url: url.clone(),
            })],
            Mode::Ladder { base, entries } => self
                .selected(entries)
                .into_iter()
                .map(|entry| match base.join(&entry.uri) {
                    Ok(resolved) => Ok(Target {
                        key: entry.key.clone(),
                        url: resolved,
                    }),
                    Err(_) => Err(entry.key.clone()),
                })
                .collect(),
        }
    }

    /// The renditions the session reads whose URIs resolve, in ladder order.
    #[cfg(test)]
    fn targets(&self, url: &Url) -> Vec<Target> {
        self.playlists(url)
            .into_iter()
            .filter_map(Result::ok)
            .collect()
    }

    /// How many renditions the session reads now.
    pub(crate) fn rendition_count(&self) -> usize {
        self.target_keys().len()
    }

    fn target_keys(&self) -> Vec<RenditionKey> {
        match &self.mode {
            Mode::Unknown => Vec::new(),
            Mode::Direct { key, .. } => vec![key.clone()],
            Mode::Ladder { entries, .. } => self
                .selected(entries)
                .into_iter()
                .map(|entry| entry.key.clone())
                .collect(),
        }
    }

    fn selected<'e>(&self, entries: &'e [LadderEntry]) -> Vec<&'e LadderEntry> {
        let narrow = match self.selection {
            RenditionSelection::All => false,
            RenditionSelection::TopAndBottom => !self.widened,
        };
        if !narrow {
            return entries.iter().collect();
        }
        let variants: Vec<&LadderEntry> = entries.iter().filter(|entry| entry.variant).collect();
        let (Some(top), Some(bottom)) = (highest(&variants), lowest(&variants)) else {
            // Nothing to rank: read what there is, as a player would have to.
            return entries.iter().collect();
        };
        entries
            .iter()
            .filter(|entry| entry.key == top.key || entry.key == bottom.key)
            .collect()
    }

    /// The lowest rendition, which `lowest every` samples.
    fn lowest_key(&self) -> Option<&RenditionKey> {
        match &self.mode {
            Mode::Unknown => None,
            Mode::Direct { key, .. } => Some(key),
            Mode::Ladder { entries, .. } => {
                let variants: Vec<&LadderEntry> =
                    entries.iter().filter(|entry| entry.variant).collect();
                lowest(&variants)
                    .or_else(|| entries.first())
                    .map(|entry| &entry.key)
            }
        }
    }

    /// The segments one completed read downloads.
    pub(crate) fn samples(&mut self, now: Instant, read: &RoundRead) -> Vec<SampleOrder> {
        let Some((view, _)) = &read.read else {
            return Vec::new();
        };
        let order = |segment: &SegmentLink| SampleOrder {
            key: read.key.clone(),
            playlist: read.url.clone(),
            segment: segment.clone(),
        };
        match self.sampling {
            Sampling::LowestEvery { every } => {
                let every = interval(every);
                let due = self.lowest_next_sample.is_none_or(|at| now >= at);
                if !due || self.lowest_key() != Some(&read.key) {
                    return Vec::new();
                }
                let Some(segment) = newest_downloadable(&view.segments) else {
                    return Vec::new();
                };
                self.lowest_next_sample = Some(now + every);
                vec![order(segment)]
            }
            Sampling::EachRenditionEvery { every } => {
                let every = interval(every);
                let ladder = self.ladder_order();
                let count = u32::try_from(ladder.len().max(1)).unwrap_or(u32::MAX);
                let state = self.renditions.entry(read.key.clone()).or_default();
                let next = *state.next_sample.get_or_insert_with(|| {
                    let index = ladder.iter().position(|key| *key == read.key).unwrap_or(0);
                    let index = u32::try_from(index).unwrap_or(0);
                    now + every.saturating_mul(index) / count
                });
                if now < next {
                    return Vec::new();
                }
                let Some(segment) = newest_downloadable(&view.segments) else {
                    return Vec::new();
                };
                state.next_sample = Some(now + every);
                vec![order(segment)]
            }
            Sampling::EveryNewSegment {} => {
                let most = self.settings.max_new_segments.max(1);
                let Some(newest) = view.segments.last().map(|segment| segment.sequence) else {
                    return Vec::new();
                };
                let state = self.renditions.entry(read.key.clone()).or_default();
                let window = u64::try_from(view.segments.len()).unwrap_or(u64::MAX);
                // A restart numbers segments afresh, far below what was listed; a stale
                // copy steps back by a segment or two and brings nothing new.
                let restarted = state
                    .last_listed
                    .is_some_and(|last| newest.saturating_add(window) < last);
                let fresh: Vec<&SegmentLink> = match state.last_listed {
                    Some(last) if !restarted => view
                        .segments
                        .iter()
                        .filter(|segment| segment.sequence > last && downloadable(segment))
                        .collect(),
                    Some(_) | None => newest_downloadable(&view.segments).into_iter().collect(),
                };
                if restarted || state.last_listed.is_none_or(|last| newest > last) {
                    state.last_listed = Some(newest);
                }
                let skip = fresh.len().saturating_sub(most);
                fresh.into_iter().skip(skip).map(order).collect()
            }
        }
    }

    /// Every key the ladder lists, in its order; the one key of a direct playlist.
    fn ladder_order(&self) -> Vec<RenditionKey> {
        match &self.mode {
            Mode::Unknown => Vec::new(),
            Mode::Direct { key, .. } => vec![key.clone()],
            Mode::Ladder { entries, .. } => entries.iter().map(|entry| entry.key.clone()).collect(),
        }
    }
}

/// A sampling interval; a non-positive one (a profile written wrong) samples once a minute.
fn interval(every: jiff::SignedDuration) -> Duration {
    Duration::try_from(every)
        .ok()
        .filter(|every| !every.is_zero())
        .unwrap_or(Duration::from_secs(60))
}

/// Gaps have no media, and a byte range would be timed as its whole file: neither is sampled.
fn downloadable(segment: &SegmentLink) -> bool {
    !segment.gap && !segment.byte_range
}

fn newest_downloadable(segments: &[SegmentLink]) -> Option<&SegmentLink> {
    segments.iter().rev().find(|segment| downloadable(segment))
}

/// The variant with the highest bandwidth; the last listed when none states one.
fn highest<'e>(variants: &[&'e LadderEntry]) -> Option<&'e LadderEntry> {
    let stated = variants
        .iter()
        .filter(|entry| entry.bandwidth.is_some())
        .copied();
    let mut best: Option<&LadderEntry> = None;
    for entry in stated {
        if best.is_none_or(|current| entry.bandwidth > current.bandwidth) {
            best = Some(entry);
        }
    }
    best.or_else(|| variants.last().copied())
}

/// The variant with the lowest bandwidth; the first listed when none states one.
fn lowest<'e>(variants: &[&'e LadderEntry]) -> Option<&'e LadderEntry> {
    let stated = variants
        .iter()
        .filter(|entry| entry.bandwidth.is_some())
        .copied();
    let mut best: Option<&LadderEntry> = None;
    for entry in stated {
        if best.is_none_or(|current| entry.bandwidth < current.bandwidth) {
            best = Some(entry);
        }
    }
    best.or_else(|| variants.first().copied())
}

#[cfg(test)]
mod tests;
