//! The pure part of a probe session: which renditions a round reads, when the next round
//! starts, and which segments it samples. No I/O and no clock of its own: `now` comes in, so
//! every rule here is tested without a network or a timer.
//!
//! **Rounds.** A session reads in rounds: the ladder when it is due (at the start, every 30 s,
//! and every round while its last read failed, so a failing ladder is judged as quickly as a
//! failing rendition), then the selected renditions together. The next round starts one target
//! duration after this one started when any playlist changed, half of one when none did (RFC
//! 8216 section 6.3.4, measured from the start of the previous load).
//!
//! **Renditions.** `all` reads every key the ladder lists, keyed as the checks key them. `top
//! and bottom` reads the highest and lowest bandwidth; when one of them fails it widens to the
//! whole ladder, because the checks never call an endpoint down while the ladder lists
//! renditions nobody read (ADR 0012), and narrows again once every rendition reads.
//!
//! **Samples.** `lowest every` downloads the newest segment of the lowest rendition at that
//! interval; `each rendition every` the newest of each rendition at that interval, staggered
//! across the ladder; `every new segment` each segment the first time a read lists it.

use std::collections::HashMap;
use std::time::Duration;

use stonefly_domain::probe::RenditionKey;
use stonefly_infra_media::{LadderEntry, LadderView, RenditionView, SegmentLink};
use stonefly_protocol::{RenditionSelection, Sampling};
use tokio::time::Instant;
use url::Url;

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
#[derive(Debug, Clone)]
enum Mode {
    /// Nothing read yet.
    Unknown,
    /// A ladder, served from `base` (after redirects), which its URIs are relative to.
    Ladder {
        base: Url,
        entries: Vec<LadderEntry>,
    },
    /// The URL is a rendition's own playlist: the stream has one rendition and no ladder.
    Direct { key: RenditionKey },
}

#[derive(Debug, Clone, Default)]
struct RenditionState {
    /// A digest of the body of the last successful read, to tell a changed playlist.
    last_body: Option<u64>,
    next_sample: Option<Instant>,
    /// The newest sequence number listed when samples were last chosen.
    last_listed: Option<u64>,
}

/// One rendition a round reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) key: RenditionKey,
    pub(crate) url: Url,
}

/// One rendition read of a round, as the plan needs it.
#[derive(Debug, Clone)]
pub(crate) struct RoundRead {
    pub(crate) key: RenditionKey,
    /// Where the read was served from, after redirects: the base of its segments' URIs.
    pub(crate) url: Url,
    /// The view and a digest of the body, when the read succeeded.
    pub(crate) read: Option<(RenditionView, u64)>,
}

/// A segment to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SampleOrder {
    pub(crate) key: RenditionKey,
    /// The URL the playlist that lists it was served from (after redirects), which its URI
    /// is relative to.
    pub(crate) playlist: Url,
    pub(crate) segment: SegmentLink,
}

#[derive(Debug)]
pub(crate) struct Plan {
    selection: RenditionSelection,
    sampling: Sampling,
    settings: PlanSettings,
    mode: Mode,
    widened: bool,
    ladder_read_at: Option<Instant>,
    ladder_ok: bool,
    target: Option<Duration>,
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
            ladder_read_at: None,
            ladder_ok: false,
            target: None,
            renditions: HashMap::new(),
            lowest_next_sample: None,
        }
    }

    /// The target duration to pace and budget by.
    pub(crate) fn target(&self) -> Duration {
        self.target.unwrap_or(self.settings.default_target)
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

    /// Whether this round reads the URL as a ladder.
    pub(crate) fn ladder_due(&self, now: Instant) -> bool {
        match self.mode {
            Mode::Direct { .. } => false,
            Mode::Unknown => true,
            Mode::Ladder { .. } => {
                !self.ladder_ok
                    || self.ladder_read_at.is_none_or(|at| {
                        now.saturating_duration_since(at) >= self.settings.ladder_every
                    })
            }
        }
    }

    /// The URL read as a ladder.
    pub(crate) fn ladder_read(&mut self, now: Instant, base: &Url, view: &LadderView) {
        self.ladder_read_at = Some(now);
        self.ladder_ok = true;
        // A rendition the ladder no longer lists is no longer read; the checks see it gone.
        self.renditions
            .retain(|key, _| view.renditions.iter().any(|entry| entry.key == *key));
        self.mode = Mode::Ladder {
            base: base.clone(),
            entries: view.renditions.clone(),
        };
    }

    /// The ladder read failed: read it again next round.
    pub(crate) fn ladder_failed(&mut self, now: Instant) {
        self.ladder_read_at = Some(now);
        self.ladder_ok = false;
    }

    /// The URL turned out to be a rendition's own playlist.
    pub(crate) fn became_direct(&mut self, key: RenditionKey) {
        self.mode = Mode::Direct { key };
    }

    /// The renditions this round reads, in ladder order. `url` is the endpoint's URL, which a
    /// direct playlist is read at.
    pub(crate) fn targets(&self, url: &Url) -> Vec<Target> {
        match &self.mode {
            Mode::Unknown => Vec::new(),
            Mode::Direct { key } => vec![Target {
                key: key.clone(),
                url: url.clone(),
            }],
            Mode::Ladder { base, entries } => self
                .selected(entries)
                .into_iter()
                .filter_map(|entry| {
                    let resolved = base.join(&entry.uri).ok()?;
                    Some(Target {
                        key: entry.key.clone(),
                        url: resolved,
                    })
                })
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
            Mode::Direct { key } => Some(key),
            Mode::Ladder { entries, .. } => {
                let variants: Vec<&LadderEntry> =
                    entries.iter().filter(|entry| entry.variant).collect();
                lowest(&variants)
                    .or_else(|| entries.first())
                    .map(|entry| &entry.key)
            }
        }
    }

    /// Records a round's rendition reads: the target duration, which playlists changed, and
    /// whether a `top and bottom` session widens or narrows. Returns whether any playlist
    /// changed since its previous read.
    pub(crate) fn after_round(&mut self, reads: &[RoundRead]) -> bool {
        let mut changed = false;
        let mut target: Option<Duration> = None;
        for read in reads {
            let Some((view, digest)) = &read.read else {
                continue;
            };
            let state = self.renditions.entry(read.key.clone()).or_default();
            if state.last_body != Some(*digest) {
                changed = true;
            }
            state.last_body = Some(*digest);
            if let Ok(stated) = Duration::try_from(view.snapshot.target_duration)
                && !stated.is_zero()
            {
                target = Some(target.map_or(stated, |longest| longest.max(stated)));
            }
        }
        if target.is_some() {
            self.target = target;
        }
        self.widen_or_narrow(reads);
        changed
    }

    fn widen_or_narrow(&mut self, reads: &[RoundRead]) {
        if self.selection != RenditionSelection::TopAndBottom {
            return;
        }
        let Mode::Ladder { entries, .. } = &self.mode else {
            return;
        };
        let failed = reads.iter().any(|read| read.read.is_none());
        if !self.widened && failed {
            tracing::info!(
                "a selected rendition failed: reading the whole ladder until all recover"
            );
            self.widened = true;
        } else if self.widened
            && !failed
            && entries
                .iter()
                .all(|entry| reads.iter().any(|read| read.key == entry.key))
        {
            tracing::info!("every rendition reads again: back to the top and bottom ones");
            self.widened = false;
        }
    }

    /// How long after this round's start the next one starts.
    pub(crate) fn next_interval(&self, changed: bool) -> Duration {
        let target = self.target();
        if changed { target } else { target / 2 }
    }

    /// The segments this round downloads.
    pub(crate) fn samples(&mut self, now: Instant, reads: &[RoundRead]) -> Vec<SampleOrder> {
        let mut orders = Vec::new();
        match self.sampling {
            Sampling::LowestEvery { every } => {
                let every = interval(every);
                let Some(lowest) = self.lowest_key().cloned() else {
                    return orders;
                };
                let due = self.lowest_next_sample.is_none_or(|at| now >= at);
                let read = reads.iter().find(|read| read.key == lowest);
                if let (
                    true,
                    Some(RoundRead {
                        url,
                        read: Some((view, _)),
                        ..
                    }),
                ) = (due, read)
                    && let Some(segment) = newest_downloadable(&view.segments)
                {
                    orders.push(SampleOrder {
                        key: lowest,
                        playlist: url.clone(),
                        segment: segment.clone(),
                    });
                    self.lowest_next_sample = Some(now + every);
                }
            }
            Sampling::EachRenditionEvery { every } => {
                let every = interval(every);
                let order = self.ladder_order();
                let count = u32::try_from(order.len().max(1)).unwrap_or(u32::MAX);
                for read in reads {
                    let Some((view, _)) = &read.read else {
                        continue;
                    };
                    let state = self.renditions.entry(read.key.clone()).or_default();
                    let next = *state.next_sample.get_or_insert_with(|| {
                        let index = order.iter().position(|key| *key == read.key).unwrap_or(0);
                        let index = u32::try_from(index).unwrap_or(0);
                        now + every.saturating_mul(index) / count
                    });
                    if now < next {
                        continue;
                    }
                    if let Some(segment) = newest_downloadable(&view.segments) {
                        orders.push(SampleOrder {
                            key: read.key.clone(),
                            playlist: read.url.clone(),
                            segment: segment.clone(),
                        });
                        state.next_sample = Some(now + every);
                    }
                }
            }
            Sampling::EveryNewSegment {} => {
                let most = self.settings.max_new_segments.max(1);
                for read in reads {
                    let Some((view, _)) = &read.read else {
                        continue;
                    };
                    let Some(newest) = view.segments.last().map(|segment| segment.sequence) else {
                        continue;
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
                    orders.extend(fresh.into_iter().skip(skip).map(|segment| SampleOrder {
                        key: read.key.clone(),
                        playlist: read.url.clone(),
                        segment: segment.clone(),
                    }));
                }
            }
        }
        orders
    }

    /// Every key the ladder lists, in its order; the one key of a direct playlist.
    fn ladder_order(&self) -> Vec<RenditionKey> {
        match &self.mode {
            Mode::Unknown => Vec::new(),
            Mode::Direct { key } => vec![key.clone()],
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
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use jiff::SignedDuration;
    use stonefly_domain::probe::{LadderSnapshot, RenditionSnapshot};

    use super::*;

    const SETTINGS: PlanSettings = PlanSettings {
        ladder_every: Duration::from_secs(30),
        default_target: Duration::from_secs(6),
        max_new_segments: 3,
    };

    fn key(raw: &str) -> RenditionKey {
        RenditionKey::parse(raw).unwrap()
    }

    fn entry(name: &str, bandwidth: Option<u64>, variant: bool) -> LadderEntry {
        LadderEntry {
            key: key(&format!("{name}/index.m3u8")),
            uri: format!("{name}/index.m3u8?t=1"),
            variant,
            bandwidth,
            resolution: None,
            codecs: None,
        }
    }

    fn ladder(entries: Vec<LadderEntry>) -> LadderView {
        LadderView {
            snapshot: LadderSnapshot {
                renditions: entries.iter().map(|entry| entry.key.clone()).collect(),
                spec_warnings: Vec::new(),
            },
            renditions: entries,
            encryption: None,
        }
    }

    fn base() -> Url {
        Url::parse("https://cdn.example.com/live/demo/master.m3u8").unwrap()
    }

    fn segments(newest: u64, count: u64) -> Vec<SegmentLink> {
        (newest.saturating_add(1).saturating_sub(count)..=newest)
            .map(|sequence| SegmentLink {
                sequence,
                uri: format!("{sequence}.ts"),
                duration: SignedDuration::from_secs(4),
                gap: false,
                byte_range: false,
            })
            .collect()
    }

    fn view(target: i64, newest: u64) -> RenditionView {
        RenditionView {
            snapshot: RenditionSnapshot {
                target_duration: SignedDuration::from_secs(target),
                newest_sequence: newest,
                segment_count: 6,
                newest_segment_duration: SignedDuration::from_secs(4),
                newest_segment_start: None,
                mean_segment_duration: SignedDuration::from_secs(4),
                cadence_spread: None,
                ended: false,
                gaps: None,
                timeline_breaks: Vec::new(),
                timeline_breaks_known_from: newest,
                spec_warnings: Vec::new(),
            },
            segments: segments(newest, 6),
            encryption: None,
            program_date_time: true,
        }
    }

    fn ok(target: &Target, newest: u64, digest: u64) -> RoundRead {
        RoundRead {
            key: target.key.clone(),
            url: target.url.clone(),
            read: Some((view(4, newest), digest)),
        }
    }

    fn failed(target: &Target) -> RoundRead {
        RoundRead {
            key: target.key.clone(),
            url: target.url.clone(),
            read: None,
        }
    }

    fn three() -> LadderView {
        ladder(vec![
            entry("720p", Some(2_800_000), true),
            entry("360p", Some(800_000), true),
            entry("540p", Some(1_500_000), true),
            entry("audio", None, false),
        ])
    }

    fn keys(targets: &[Target]) -> Vec<&str> {
        targets.iter().map(|target| target.key.as_str()).collect()
    }

    #[test]
    fn all_reads_every_key_the_ladder_lists_at_its_own_uri() {
        let now = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::All,
            Sampling::EveryNewSegment {},
            SETTINGS,
        );
        assert!(plan.ladder_due(now));
        assert_eq!(plan.targets(&base()), []);
        plan.ladder_read(now, &base(), &three());
        let targets = plan.targets(&base());
        assert_eq!(
            keys(&targets),
            [
                "720p/index.m3u8",
                "360p/index.m3u8",
                "540p/index.m3u8",
                "audio/index.m3u8"
            ]
        );
        assert_eq!(
            targets[0].url.as_str(),
            "https://cdn.example.com/live/demo/720p/index.m3u8?t=1"
        );
    }

    #[test]
    fn the_ladder_is_read_again_every_30_s_and_every_round_while_it_fails() {
        let start = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::All,
            Sampling::EveryNewSegment {},
            SETTINGS,
        );
        plan.ladder_read(start, &base(), &three());
        assert!(!plan.ladder_due(start + Duration::from_secs(29)));
        assert!(plan.ladder_due(start + Duration::from_secs(30)));
        plan.ladder_failed(start + Duration::from_secs(30));
        assert!(plan.ladder_due(start + Duration::from_secs(31)));
        // The previous ladder's renditions are still read while it fails.
        assert_eq!(plan.targets(&base()).len(), 4);

        plan.became_direct(key("index.m3u8"));
        assert!(!plan.ladder_due(start + Duration::from_secs(300)));
        assert_eq!(plan.targets(&base())[0].url, base());
    }

    #[test]
    fn top_and_bottom_widens_on_a_failure_and_narrows_once_all_recover() {
        let now = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::TopAndBottom,
            Sampling::LowestEvery {
                every: SignedDuration::from_mins(1),
            },
            SETTINGS,
        );
        plan.ladder_read(now, &base(), &three());
        let narrow = plan.targets(&base());
        assert_eq!(keys(&narrow), ["720p/index.m3u8", "360p/index.m3u8"]);

        // The top one fails: the next round reads the whole ladder.
        plan.after_round(&[failed(&narrow[0]), ok(&narrow[1], 10, 1)]);
        assert!(plan.widened());
        let wide = plan.targets(&base());
        assert_eq!(wide.len(), 4);

        // Still one failing: stays wide.
        let mut reads: Vec<RoundRead> = wide.iter().map(|target| ok(target, 11, 2)).collect();
        reads[0] = failed(&wide[0]);
        plan.after_round(&reads);
        assert!(plan.widened());

        // Every rendition reads: back to two.
        let reads: Vec<RoundRead> = wide.iter().map(|target| ok(target, 12, 3)).collect();
        plan.after_round(&reads);
        assert!(!plan.widened());
        assert_eq!(
            keys(&plan.targets(&base())),
            ["720p/index.m3u8", "360p/index.m3u8"]
        );
    }

    #[test]
    fn top_and_bottom_without_bandwidths_takes_the_first_and_last_variants() {
        let now = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::TopAndBottom,
            Sampling::EveryNewSegment {},
            SETTINGS,
        );
        plan.ladder_read(
            now,
            &base(),
            &ladder(vec![
                entry("a", None, true),
                entry("b", None, true),
                entry("c", None, true),
            ]),
        );
        assert_eq!(
            keys(&plan.targets(&base())),
            ["a/index.m3u8", "c/index.m3u8"]
        );
        // Only alternatives: nothing to rank, so all of them.
        plan.ladder_read(
            now,
            &base(),
            &ladder(vec![entry("en", None, false), entry("fr", None, false)]),
        );
        assert_eq!(plan.targets(&base()).len(), 2);
        // One variant: one read.
        plan.ladder_read(now, &base(), &ladder(vec![entry("only", Some(1), true)]));
        assert_eq!(keys(&plan.targets(&base())), ["only/index.m3u8"]);
    }

    #[test]
    fn the_next_round_is_one_target_after_a_change_and_half_of_one_otherwise() {
        let now = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::All,
            Sampling::EveryNewSegment {},
            SETTINGS,
        );
        // No playlist read yet: the default target.
        assert_eq!(plan.next_interval(false), Duration::from_secs(3));
        plan.ladder_read(now, &base(), &ladder(vec![entry("a", Some(1), true)]));
        let target = &plan.targets(&base())[0];
        assert!(
            plan.after_round(&[ok(target, 10, 7)]),
            "a first read is a change"
        );
        assert_eq!(plan.next_interval(true), Duration::from_secs(4));
        assert!(!plan.after_round(&[ok(target, 10, 7)]), "the same body");
        assert_eq!(plan.next_interval(false), Duration::from_secs(2));
        assert!(plan.after_round(&[ok(target, 11, 8)]));
        // A failed round changes nothing and keeps the last target.
        assert!(!plan.after_round(&[failed(target)]));
        assert_eq!(plan.target(), Duration::from_secs(4));
    }

    #[test]
    fn lowest_every_samples_the_lowest_rendition_once_per_interval() {
        let start = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::TopAndBottom,
            Sampling::LowestEvery {
                every: SignedDuration::from_mins(1),
            },
            SETTINGS,
        );
        plan.ladder_read(start, &base(), &three());
        let targets = plan.targets(&base());
        let reads: Vec<RoundRead> = targets.iter().map(|target| ok(target, 20, 1)).collect();
        let orders = plan.samples(start, &reads);
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].key.as_str(), "360p/index.m3u8");
        assert_eq!(orders[0].segment.sequence, 20);
        assert!(
            plan.samples(start + Duration::from_secs(59), &reads)
                .is_empty()
        );
        assert_eq!(
            plan.samples(start + Duration::from_secs(60), &reads).len(),
            1
        );
    }

    #[test]
    fn each_rendition_every_staggers_the_ladder_across_the_interval() {
        let start = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::All,
            Sampling::EachRenditionEvery {
                every: SignedDuration::from_mins(1),
            },
            SETTINGS,
        );
        plan.ladder_read(start, &base(), &three());
        let targets = plan.targets(&base());
        let reads: Vec<RoundRead> = targets.iter().map(|target| ok(target, 30, 1)).collect();
        let mut sampled: Vec<(u64, &str)> = Vec::new();
        for second in 0..=120 {
            let now = start + Duration::from_secs(second);
            for order in plan.samples(now, &reads) {
                sampled.push((
                    second,
                    if order.key.as_str().starts_with("720") {
                        "720"
                    } else if order.key.as_str().starts_with("360") {
                        "360"
                    } else if order.key.as_str().starts_with("540") {
                        "540"
                    } else {
                        "audio"
                    },
                ));
            }
        }
        // Four renditions over a minute: one every 15 s, then each again a minute later.
        assert_eq!(
            sampled,
            [
                (0, "720"),
                (15, "360"),
                (30, "540"),
                (45, "audio"),
                (60, "720"),
                (75, "360"),
                (90, "540"),
                (105, "audio"),
                (120, "720"),
            ]
        );
    }

    #[test]
    fn every_new_segment_samples_each_segment_once_and_skips_what_has_no_media() {
        let now = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::All,
            Sampling::EveryNewSegment {},
            SETTINGS,
        );
        plan.ladder_read(now, &base(), &ladder(vec![entry("a", Some(1), true)]));
        let target = plan.targets(&base()).remove(0);
        let sequences = |orders: Vec<SampleOrder>| -> Vec<u64> {
            orders
                .into_iter()
                .map(|order| order.segment.sequence)
                .collect()
        };
        // The first read samples the newest only, not the whole window.
        assert_eq!(sequences(plan.samples(now, &[ok(&target, 10, 1)])), [10]);
        assert_eq!(
            sequences(plan.samples(now, &[ok(&target, 10, 1)])),
            [] as [u64; 0]
        );
        assert_eq!(
            sequences(plan.samples(now, &[ok(&target, 12, 2)])),
            [11, 12]
        );
        // Missed reads: at most three of the new ones, the newest.
        assert_eq!(
            sequences(plan.samples(now, &[ok(&target, 17, 3)])),
            [15, 16, 17]
        );
        // A stale copy one behind brings nothing.
        assert_eq!(
            sequences(plan.samples(now, &[ok(&target, 16, 4)])),
            [] as [u64; 0]
        );
        // A restart numbers afresh: sample its newest.
        assert_eq!(sequences(plan.samples(now, &[ok(&target, 3, 5)])), [3]);
        assert_eq!(sequences(plan.samples(now, &[ok(&target, 4, 6)])), [4]);
        // Gaps and byte ranges are not downloaded.
        let mut read = ok(&target, 6, 7);
        if let Some((view, _)) = &mut read.read {
            view.segments[4].gap = true;
            view.segments[5].byte_range = true;
        }
        assert_eq!(sequences(plan.samples(now, &[read])), [] as [u64; 0]);
        assert_eq!(
            sequences(plan.samples(now, &[failed(&target)])),
            [] as [u64; 0]
        );
    }

    #[test]
    fn a_rendition_the_ladder_drops_is_no_longer_read() {
        let now = Instant::now();
        let mut plan = Plan::new(
            RenditionSelection::All,
            Sampling::EveryNewSegment {},
            SETTINGS,
        );
        plan.ladder_read(now, &base(), &three());
        let reads: Vec<RoundRead> = plan
            .targets(&base())
            .iter()
            .map(|target| ok(target, 5, 1))
            .collect();
        plan.after_round(&reads);
        plan.ladder_read(
            now,
            &base(),
            &ladder(vec![entry("720p", Some(2_800_000), true)]),
        );
        assert_eq!(keys(&plan.targets(&base())), ["720p/index.m3u8"]);
        assert_eq!(plan.renditions.len(), 1);
        assert!(!plan.is_unknown());
    }

    #[test]
    fn a_zero_sampling_interval_falls_back_to_a_minute() {
        assert_eq!(interval(SignedDuration::ZERO), Duration::from_secs(60));
        assert_eq!(
            interval(SignedDuration::from_secs(-5)),
            Duration::from_secs(60)
        );
        assert_eq!(
            interval(SignedDuration::from_secs(5)),
            Duration::from_secs(5)
        );
    }
}
