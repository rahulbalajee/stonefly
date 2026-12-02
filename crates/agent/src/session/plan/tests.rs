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
            longest_segment_duration: None,
            skipped_segments: None,
        },
        segments: segments(newest, 6),
        encryption: None,
        program_date_time: true,
    }
}

fn ok_with(target: &Target, td: i64, newest: u64, digest: u64) -> RoundRead {
    RoundRead {
        key: target.key.clone(),
        url: target.url.clone(),
        read: Some((view(td, newest), digest)),
    }
}

fn ok(target: &Target, newest: u64, digest: u64) -> RoundRead {
    ok_with(target, 4, newest, digest)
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

fn renditions(due: &[Playlist]) -> Vec<Target> {
    due.iter()
        .filter_map(|playlist| match playlist {
            Playlist::Rendition(target) => Some(target.clone()),
            Playlist::Ladder | Playlist::Unresolvable(_) => None,
        })
        .collect()
}

fn keys(due: &[Playlist]) -> Vec<String> {
    due.iter()
        .map(|playlist| match playlist {
            Playlist::Ladder => "ladder".to_owned(),
            Playlist::Rendition(target) => target.key.as_str().to_owned(),
            Playlist::Unresolvable(key) => format!("unresolvable {}", key.as_str()),
        })
        .collect()
}

/// A plan whose ladder, `view`, was read at `now`.
fn after_ladder(
    selection: RenditionSelection,
    sampling: Sampling,
    now: Instant,
    view: &LadderView,
) -> Plan {
    let mut plan = Plan::new(selection, sampling, SETTINGS);
    assert_eq!(keys(&plan.due(now, &base())), ["ladder"]);
    plan.ladder_read(now, &base(), view);
    plan
}

fn all() -> (RenditionSelection, Sampling) {
    (RenditionSelection::All, Sampling::EveryNewSegment {})
}

#[test]
fn all_reads_every_key_the_ladder_lists_at_its_own_uri() {
    let now = Instant::now();
    let (selection, sampling) = all();
    let mut plan = Plan::new(selection, sampling, SETTINGS);
    assert_eq!(plan.next_wake(now), Some(now));
    assert_eq!(keys(&plan.due(now, &base())), ["ladder"]);
    // Nothing else to read until the ladder has been.
    assert_eq!(plan.next_wake(now), None);
    assert!(plan.due(now, &base()).is_empty());
    plan.ladder_read(now, &base(), &three());
    let due = plan.due(now, &base());
    assert_eq!(
        keys(&due),
        [
            "720p/index.m3u8",
            "360p/index.m3u8",
            "540p/index.m3u8",
            "audio/index.m3u8"
        ]
    );
    assert_eq!(
        renditions(&due)[0].url.as_str(),
        "https://cdn.example.com/live/demo/720p/index.m3u8?t=1"
    );
    // Each is being read: none is due again, and the ladder waits its 30 s.
    assert_eq!(plan.next_wake(now), Some(now + Duration::from_secs(30)));
}

#[test]
fn each_playlist_reloads_on_its_own_target_after_its_own_read() {
    let start = Instant::now();
    let (selection, sampling) = all();
    let mut plan = after_ladder(
        selection,
        sampling,
        start,
        &ladder(vec![
            entry("video", Some(2), true),
            entry("subs", None, false),
        ]),
    );
    let due = renditions(&plan.due(start, &base()));
    let (video, subs) = (&due[0], &due[1]);
    // The video changes every read and states 4 s; the subtitles state ten minutes.
    plan.rendition_read(start, &ok_with(video, 4, 10, 1));
    plan.rendition_read(start, &ok_with(subs, 600, 3, 9));
    assert_eq!(plan.next_wake(start), Some(start + Duration::from_secs(4)));
    let at = start + Duration::from_secs(4);
    assert_eq!(keys(&plan.due(at, &base())), ["video/index.m3u8"]);
    // Unchanged: half its target.
    plan.rendition_read(at, &ok_with(video, 4, 10, 1));
    assert_eq!(plan.next_wake(at), Some(at + Duration::from_secs(2)));
    // A failed read: half its target too.
    let at = at + Duration::from_secs(2);
    assert_eq!(keys(&plan.due(at, &base())), ["video/index.m3u8"]);
    plan.rendition_read(at, &failed(video));
    assert_eq!(plan.next_wake(at), Some(at + Duration::from_secs(2)));
    // Ten minutes are held to 30 s: the subtitles are due 30 s after their read, with the
    // ladder.
    let at = start + Duration::from_secs(30);
    let due = keys(&plan.due(at, &base()));
    assert!(due.contains(&"subs/index.m3u8".to_owned()), "{due:?}");
    assert!(due.contains(&"ladder".to_owned()), "{due:?}");
    assert_eq!(plan.pace(&Playlist::Rendition(subs.clone())), MAX_TARGET);
    assert_eq!(
        plan.pace(&Playlist::Rendition(video.clone())),
        Duration::from_secs(4)
    );
    // The ladder is paced by the quickest rendition.
    assert_eq!(plan.pace(&Playlist::Ladder), Duration::from_secs(4));
}

#[test]
fn a_stated_target_is_held_within_the_bounds() {
    let start = Instant::now();
    let (selection, sampling) = all();
    let mut plan = after_ladder(
        selection,
        sampling,
        start,
        &ladder(vec![entry("a", Some(1), true)]),
    );
    let target = renditions(&plan.due(start, &base())).remove(0);
    // Zero, as a broken playlist states it: read once a second at most.
    plan.rendition_read(start, &ok_with(&target, 0, 1, 1));
    assert_eq!(plan.next_wake(start), Some(start + MIN_TARGET));
    assert_eq!(plan.pace(&Playlist::Rendition(target)), MIN_TARGET);
}

#[test]
fn a_read_still_in_flight_is_not_started_again() {
    let start = Instant::now();
    let (selection, sampling) = all();
    let mut plan = after_ladder(selection, sampling, start, &three());
    let due = renditions(&plan.due(start, &base()));
    for target in &due[1..] {
        plan.rendition_read(start, &ok(target, 5, 1));
    }
    // 720p hangs: the others come due, it does not.
    let later = start + Duration::from_secs(4);
    assert_eq!(
        keys(&plan.due(later, &base())),
        ["360p/index.m3u8", "540p/index.m3u8", "audio/index.m3u8"]
    );
    // Once it answers, its next read is paced from when it started.
    plan.rendition_read(start, &ok(&due[0], 5, 1));
    assert_eq!(keys(&plan.due(later, &base())), ["720p/index.m3u8"]);
}

#[test]
fn the_ladder_is_read_again_every_30_s_and_while_it_fails_as_often_as_the_quickest_playlist() {
    let start = Instant::now();
    let (selection, sampling) = all();
    let mut plan = Plan::new(selection, sampling, SETTINGS);
    assert_eq!(keys(&plan.due(start, &base())), ["ladder"]);
    // No rendition read yet: half the default target.
    plan.ladder_failed(start);
    assert_eq!(plan.next_wake(start), Some(start + Duration::from_secs(3)));
    let at = start + Duration::from_secs(3);
    assert_eq!(keys(&plan.due(at, &base())), ["ladder"]);
    plan.ladder_read(at, &base(), &three());
    let due = renditions(&plan.due(at, &base()));
    for target in &due {
        plan.rendition_read(at, &ok(target, 5, 1));
    }
    let at = at + Duration::from_secs(30);
    // The ladder is due with every rendition, which are all being read from here.
    assert_eq!(plan.due(at, &base()).len(), 5);
    plan.ladder_failed(at);
    // The previous ladder's renditions are still read while it fails, and the ladder is read
    // again at half the quickest one's target.
    assert_eq!(plan.next_wake(at), Some(at + Duration::from_secs(2)));
    assert_eq!(plan.target_keys().len(), 4);
    assert!(!plan.ladder_due(at + Duration::from_secs(1)));
    assert!(plan.ladder_due(at + Duration::from_secs(2)));

    plan.became_direct(key("index.m3u8"));
    assert!(!plan.ladder_due(start + Duration::from_secs(300)));
}

#[test]
fn top_and_bottom_widens_on_a_failure_and_narrows_once_all_recover() {
    let now = Instant::now();
    let mut plan = after_ladder(
        RenditionSelection::TopAndBottom,
        Sampling::LowestEvery {
            every: SignedDuration::from_mins(1),
        },
        now,
        &three(),
    );
    let narrow = renditions(&plan.due(now, &base()));
    assert_eq!(
        narrow.iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
        ["720p/index.m3u8", "360p/index.m3u8"]
    );
    plan.rendition_read(now, &ok(&narrow[1], 10, 1));
    // The top one fails: the others the ladder lists are due at once.
    plan.rendition_read(now, &failed(&narrow[0]));
    assert!(plan.widened());
    assert_eq!(
        keys(&plan.due(now, &base())),
        ["540p/index.m3u8", "audio/index.m3u8"]
    );
    let wide = plan.targets(&base());
    assert_eq!(wide.len(), 4);
    for target in &wide[2..] {
        plan.rendition_read(now, &ok(target, 11, 2));
    }
    // Still one failing: stays wide.
    assert!(plan.widened());
    // Its latest read succeeds and every other's did: back to two.
    plan.rendition_read(now, &ok(&wide[0], 12, 3));
    assert!(!plan.widened());
    assert_eq!(plan.target_keys().len(), 2);
    // Widened again, the others must each be read again before it narrows.
    plan.rendition_read(now, &failed(&wide[0]));
    assert!(plan.widened());
    plan.rendition_read(now, &ok(&wide[0], 13, 4));
    assert!(plan.widened(), "540p and audio not read since");
}

#[test]
fn a_rendition_whose_uri_does_not_resolve_falls_due_and_fails_like_a_read() {
    let now = Instant::now();
    let mut entries = three().renditions;
    // The bottom one, which `top and bottom` reads: an IPv6 host left open.
    entries[1].uri = "http://[::1/360p/index.m3u8".to_owned();
    let view = ladder(entries);
    let mut plan = after_ladder(
        RenditionSelection::TopAndBottom,
        Sampling::LowestEvery {
            every: SignedDuration::from_mins(1),
        },
        now,
        &view,
    );
    let bottom = view.renditions[1].key.clone();
    assert_eq!(
        keys(&plan.due(now, &base())),
        [
            "720p/index.m3u8".to_owned(),
            format!("unresolvable {}", bottom.as_str())
        ]
    );
    assert_eq!(
        plan.pace(&Playlist::Unresolvable(bottom.clone())),
        SETTINGS.default_target
    );
    // Nothing is requested; it counts as a failed read, so `top and bottom` reads the whole
    // ladder until it reads well, and it falls due again as a failed read does.
    plan.unresolvable(now, &bottom);
    assert!(plan.widened());
    let later = now + SETTINGS.default_target / 2;
    assert!(
        keys(&plan.due(later, &base())).contains(&format!("unresolvable {}", bottom.as_str())),
        "due again half a target later"
    );
}

#[test]
fn debug_shows_no_token_of_a_url_the_plan_holds() {
    let now = Instant::now();
    let secret_base =
        Url::parse("https://cdn.example.com/live/demo/master.m3u8?token=s3cr3t-base").unwrap();
    let mut plan = Plan::new(
        RenditionSelection::All,
        Sampling::EveryNewSegment {},
        SETTINGS,
    );
    plan.due(now, &secret_base);
    plan.ladder_read(now, &secret_base, &three());
    let target = Target {
        key: key("720p/index.m3u8"),
        url: Url::parse("https://cdn.example.com/live/720p/index.m3u8?token=s3cr3t-target")
            .unwrap(),
    };
    let read = ok(&target, 10, 1);
    let order = SampleOrder {
        key: target.key.clone(),
        playlist: target.url.clone(),
        segment: SegmentLink {
            sequence: 10,
            uri: "10.ts?token=s3cr3t-segment".to_owned(),
            duration: SignedDuration::from_secs(4),
            gap: false,
            byte_range: false,
        },
    };
    for shown in [
        format!("{plan:?}"),
        format!("{target:?}"),
        format!("{:?}", Playlist::Rendition(target.clone())),
        format!("{read:?}"),
        format!("{order:?}"),
    ] {
        assert!(!shown.contains("s3cr3t"), "{shown}");
        assert!(
            shown.contains("REDACTED") || shown.contains("bytes"),
            "{shown}"
        );
    }
    assert!(format!("{target:?}").contains("cdn.example.com/live/720p/index.m3u8"));
}

#[test]
fn top_and_bottom_without_bandwidths_takes_the_first_and_last_variants() {
    let now = Instant::now();
    let mut plan = after_ladder(
        RenditionSelection::TopAndBottom,
        Sampling::EveryNewSegment {},
        now,
        &ladder(vec![
            entry("a", None, true),
            entry("b", None, true),
            entry("c", None, true),
        ]),
    );
    assert_eq!(
        plan.target_keys(),
        [key("a/index.m3u8"), key("c/index.m3u8")]
    );
    // Only alternatives: nothing to rank, so all of them.
    plan.ladder_read(
        now,
        &base(),
        &ladder(vec![entry("en", None, false), entry("fr", None, false)]),
    );
    assert_eq!(plan.target_keys().len(), 2);
    // One variant: one read.
    plan.ladder_read(now, &base(), &ladder(vec![entry("only", Some(1), true)]));
    assert_eq!(plan.target_keys(), [key("only/index.m3u8")]);
}

#[test]
fn a_round_waits_half_its_quickest_target_for_its_slowest_read() {
    let now = Instant::now();
    let (selection, sampling) = all();
    let mut plan = after_ladder(
        selection,
        sampling,
        now,
        &ladder(vec![
            entry("video", Some(2), true),
            entry("subs", None, false),
        ]),
    );
    let due = plan.due(now, &base());
    // Nothing read yet: half the default.
    assert_eq!(plan.round_wait(&due), Duration::from_secs(3));
    let targets = renditions(&due);
    plan.rendition_read(now, &ok_with(&targets[0], 2, 1, 1));
    plan.rendition_read(now, &ok_with(&targets[1], 600, 1, 1));
    assert_eq!(plan.round_wait(&due), Duration::from_secs(1));
    assert_eq!(plan.round_wait(&due[1..]), Duration::from_secs(15));
    assert_eq!(plan.round_wait(&[]), Duration::from_secs(3));
}

#[test]
fn lowest_every_samples_the_lowest_rendition_once_per_interval() {
    let start = Instant::now();
    let mut plan = after_ladder(
        RenditionSelection::TopAndBottom,
        Sampling::LowestEvery {
            every: SignedDuration::from_mins(1),
        },
        start,
        &three(),
    );
    let targets = plan.targets(&base());
    // The top one's read samples nothing; the lowest one's does.
    assert!(plan.samples(start, &ok(&targets[0], 20, 1)).is_empty());
    let orders = plan.samples(start, &ok(&targets[1], 20, 1));
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].key.as_str(), "360p/index.m3u8");
    assert_eq!(orders[0].segment.sequence, 20);
    assert!(
        plan.samples(start + Duration::from_secs(59), &ok(&targets[1], 20, 1))
            .is_empty()
    );
    assert!(
        plan.samples(start + Duration::from_secs(60), &failed(&targets[1]))
            .is_empty()
    );
    assert_eq!(
        plan.samples(start + Duration::from_secs(60), &ok(&targets[1], 21, 1))
            .len(),
        1
    );
}

#[test]
fn each_rendition_every_staggers_the_ladder_across_the_interval() {
    let start = Instant::now();
    let mut plan = after_ladder(
        RenditionSelection::All,
        Sampling::EachRenditionEvery {
            every: SignedDuration::from_mins(1),
        },
        start,
        &three(),
    );
    let targets = plan.targets(&base());
    let mut sampled: Vec<(u64, &str)> = Vec::new();
    for second in 0..=120 {
        let now = start + Duration::from_secs(second);
        for target in &targets {
            for order in plan.samples(now, &ok(target, 30, 1)) {
                let name = order.key.as_str();
                sampled.push((
                    second,
                    ["720", "360", "540", "audio"]
                        .into_iter()
                        .find(|prefix| name.starts_with(prefix))
                        .unwrap(),
                ));
            }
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
    let (selection, sampling) = all();
    let mut plan = after_ladder(
        selection,
        sampling,
        now,
        &ladder(vec![entry("a", Some(1), true)]),
    );
    let target = plan.targets(&base()).remove(0);
    let sequences = |orders: Vec<SampleOrder>| -> Vec<u64> {
        orders
            .into_iter()
            .map(|order| order.segment.sequence)
            .collect()
    };
    // The first read samples the newest only, not the whole window.
    assert_eq!(sequences(plan.samples(now, &ok(&target, 10, 1))), [10]);
    assert_eq!(
        sequences(plan.samples(now, &ok(&target, 10, 1))),
        [] as [u64; 0]
    );
    assert_eq!(sequences(plan.samples(now, &ok(&target, 12, 2))), [11, 12]);
    // Missed reads: at most three of the new ones, the newest.
    assert_eq!(
        sequences(plan.samples(now, &ok(&target, 17, 3))),
        [15, 16, 17]
    );
    // A stale copy one behind brings nothing.
    assert_eq!(
        sequences(plan.samples(now, &ok(&target, 16, 4))),
        [] as [u64; 0]
    );
    // A restart numbers afresh: sample its newest.
    assert_eq!(sequences(plan.samples(now, &ok(&target, 3, 5))), [3]);
    assert_eq!(sequences(plan.samples(now, &ok(&target, 4, 6))), [4]);
    // Gaps and byte ranges are not downloaded.
    let mut read = ok(&target, 6, 7);
    if let Some((view, _)) = &mut read.read {
        view.segments[4].gap = true;
        view.segments[5].byte_range = true;
    }
    assert_eq!(sequences(plan.samples(now, &read)), [] as [u64; 0]);
    assert_eq!(
        sequences(plan.samples(now, &failed(&target))),
        [] as [u64; 0]
    );
    let mut empty = ok(&target, 7, 8);
    if let Some((view, _)) = &mut empty.read {
        view.segments.clear();
    }
    assert!(plan.samples(now, &empty).is_empty());
}

#[test]
fn a_rendition_the_ladder_drops_is_no_longer_read() {
    let now = Instant::now();
    let (selection, sampling) = all();
    let mut plan = after_ladder(selection, sampling, now, &three());
    let due = renditions(&plan.due(now, &base()));
    plan.rendition_read(now, &ok(&due[0], 5, 1));
    plan.ladder_read(
        now,
        &base(),
        &ladder(vec![entry("720p", Some(2_800_000), true)]),
    );
    // A read of a dropped one, in flight while the ladder changed, leaves nothing behind.
    plan.rendition_read(now, &ok(&due[1], 5, 1));
    assert_eq!(plan.target_keys(), [key("720p/index.m3u8")]);
    assert_eq!(plan.renditions.len(), 1);
    assert!(!plan.is_unknown());
}

#[test]
fn a_direct_playlist_is_read_at_the_endpoints_url_without_a_ladder() {
    let now = Instant::now();
    let (selection, sampling) = all();
    let mut plan = Plan::new(selection, sampling, SETTINGS);
    assert_eq!(keys(&plan.due(now, &base())), ["ladder"]);
    plan.became_direct(key("index.m3u8"));
    // The read that showed it is a media playlist is its first rendition read.
    assert_eq!(plan.next_wake(now), None);
    let target = Target {
        key: key("index.m3u8"),
        url: base(),
    };
    plan.rendition_read(now, &ok(&target, 5, 1));
    let at = now + Duration::from_secs(4);
    assert_eq!(plan.next_wake(now), Some(at));
    let due = plan.due(at, &base());
    assert_eq!(due, [Playlist::Rendition(target)]);
    assert_eq!(plan.ladder_order(), [key("index.m3u8")]);
}

#[test]
fn a_direct_url_that_answers_with_a_ladder_twice_in_a_row_is_read_as_the_ladder() {
    let now = Instant::now();
    let (selection, sampling) = all();
    let mut plan = Plan::new(selection, sampling, SETTINGS);
    plan.due(now, &base());
    plan.became_direct(key("master.m3u8"));
    let target = Target {
        key: key("master.m3u8"),
        url: base(),
    };
    plan.rendition_read(now, &ok(&target, 5, 1));
    let ladder_again =
        |plan: &mut Plan| plan.ladder_at_direct_url(now, &target.key, &base(), &three());

    // One ladder, then the media playlist again: a one-off, which stays a failed read.
    assert!(!ladder_again(&mut plan));
    plan.rendition_read(now, &failed(&target));
    plan.rendition_read(now, &ok(&target, 6, 2));
    assert!(!ladder_again(&mut plan));
    plan.rendition_read(now, &failed(&target));
    assert_eq!(plan.target_keys(), [key("master.m3u8")]);
    assert!(!plan.ladder_due(now + Duration::from_secs(300)));

    // A failed read between two ladders shows neither: the second is the ladder's read, and
    // the ladder's renditions are read at once, the ladder again 30 s after.
    plan.rendition_read(now, &failed(&target));
    assert!(ladder_again(&mut plan));
    assert_eq!(
        keys(&plan.due(now, &base())),
        [
            "720p/index.m3u8",
            "360p/index.m3u8",
            "540p/index.m3u8",
            "audio/index.m3u8"
        ]
    );
    assert!(!plan.renditions.contains_key(&key("master.m3u8")));
    assert_eq!(plan.next_wake(now), Some(now + Duration::from_secs(30)));

    // A ladder stays one: its rendition answering with a ladder is only a failed read.
    let rendition = key("720p/index.m3u8");
    assert!(!plan.ladder_at_direct_url(now, &rendition, &base(), &three()));
    assert!(!plan.ladder_at_direct_url(now, &rendition, &base(), &three()));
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

/// One playlist of a simulated stream: its ladder entry, the target duration it states, and
/// when within that duration its body changes (a new segment appears).
struct Simulated {
    entry: LadderEntry,
    target: u64,
    phase_ms: u64,
}

/// How the simulated network and timer behave.
#[derive(Clone, Copy)]
enum Network {
    /// Every request answers in 100 ms and sees the body as it was 50 ms after it started;
    /// the session wakes exactly when a playlist falls due.
    Exact,
    /// Requests answer in 40 to 160 ms, seeing the body halfway, and the session wakes 1 ms
    /// late, as a timer does: playlists read together drift apart whenever one of them
    /// sees its body unchanged and the others do not.
    Jittered,
}

/// What a session reads in an hour of a live stream: the rounds it reports (one stored row
/// each on the server, ADR 0015) and the playlist requests it makes. The first minute, which
/// starts every schedule, is not counted.
fn an_hour_of(playlists: &[Simulated], network: Network) -> (u64, u64) {
    let origin = Instant::now();
    let ladder = ladder(
        playlists
            .iter()
            .map(|playlist| playlist.entry.clone())
            .collect(),
    );
    let (selection, sampling) = all();
    let mut plan = Plan::new(selection, sampling, SETTINGS);
    let counted_from = origin + Duration::from_secs(60);
    let until = counted_from + Duration::from_secs(3_600);
    // A fixed pseudo-random sequence (a 64-bit LCG), so every run measures the same.
    let mut seed: u64 = 0x5eed;
    let mut latency = move || match network {
        Network::Exact => Duration::from_millis(100),
        Network::Jittered => {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            Duration::from_millis(40 + (seed >> 33) % 121)
        }
    };
    let late = match network {
        Network::Exact => Duration::ZERO,
        Network::Jittered => Duration::from_millis(1),
    };
    // Reads in flight: when each answers, what it read, when it started, and when the
    // server answered it.
    let mut in_flight: Vec<(Instant, Playlist, Instant, Instant)> = Vec::new();
    let (mut rows, mut reads) = (0, 0);
    let mut now = origin;
    while now < until {
        in_flight.sort_by_key(|(answers, ..)| *answers);
        while in_flight
            .first()
            .is_some_and(|(answers, ..)| *answers <= now)
        {
            let (_, playlist, started, seen) = in_flight.remove(0);
            match playlist {
                Playlist::Ladder => plan.ladder_read(started, &base(), &ladder),
                Playlist::Rendition(target) => {
                    let simulated = playlists
                        .iter()
                        .find(|playlist| playlist.entry.key == target.key)
                        .unwrap();
                    let since = seen
                        .duration_since(origin)
                        .saturating_sub(Duration::from_millis(simulated.phase_ms));
                    let newest = since.as_secs() / simulated.target;
                    let td = i64::try_from(simulated.target).unwrap();
                    plan.rendition_read(started, &ok_with(&target, td, newest, newest));
                }
                Playlist::Unresolvable(_) => unreachable!("every URI resolves"),
            }
        }
        let due = plan.due(now, &base());
        if !due.is_empty() && now >= counted_from {
            rows += 1;
            reads += due.len() as u64;
        }
        for playlist in due {
            let took = latency();
            in_flight.push((now + took, playlist, now, now + took / 2));
        }
        let answer = in_flight.iter().map(|(answers, ..)| *answers).min();
        now = match (plan.next_wake(now).map(|wake| wake + late), answer) {
            (Some(wake), Some(answer)) => wake.min(answer),
            (Some(at), None) | (None, Some(at)) => at,
            (None, None) => break,
        };
    }
    (rows, reads)
}

/// The ladder of the sizing in ADR 0015: five video variants, two audio renditions and one
/// subtitle rendition, the video changing at the start of each target duration, the audio
/// `audio_ms` into it, the subtitles every `subtitle_target` seconds.
fn typical(target: u64, audio_ms: u64, subtitle_target: u64) -> Vec<Simulated> {
    let mut playlists: Vec<Simulated> = (0..5_u64)
        .map(|index| Simulated {
            entry: entry(&format!("v{index}"), Some(800_000 * (index + 1)), true),
            target,
            phase_ms: 0,
        })
        .collect();
    playlists.extend((0..2).map(|index| Simulated {
        entry: entry(&format!("a{index}"), None, false),
        target,
        phase_ms: audio_ms,
    }));
    playlists.push(Simulated {
        entry: entry("subs", None, false),
        target: subtitle_target,
        phase_ms: 0,
    });
    playlists
}

#[test]
fn rows_an_endpoint_stores_an_hour_for_typical_ladders() {
    // The numbers ADR 0015 sizes storage by. Before each playlist ran on its own schedule,
    // a session read every playlist together, one round (one row) per target duration (the
    // longest of the round's): 1,800, 900 and 600 rows an hour at 2, 4 and 6 s.
    let mut measured = Vec::new();
    for target in [2, 4, 6] {
        let mut row = vec![target];
        for (audio_ms, subtitles, network) in [
            (0, target, Network::Exact),
            (target * 500, target, Network::Exact),
            (0, target, Network::Jittered),
            (target * 500, target, Network::Jittered),
            (0, 30, Network::Jittered),
        ] {
            let (rows, reads) = an_hour_of(&typical(target, audio_ms, subtitles), network);
            eprintln!(
                "target {target} s, audio {audio_ms} ms apart, subtitles every {subtitles} s, \
                 {}: {rows} rows, {reads} reads an hour",
                match network {
                    Network::Exact => "exact",
                    Network::Jittered => "jittered",
                }
            );
            row.push(rows);
        }
        measured.push(row);
    }
    // In step, the ladder's read every 30 s is a row of its own: 120 an hour more than
    // before. Audio changing half a target duration after video splits the reads into two
    // rounds a target duration. Subtitles stating 30 s are read every 30 s instead of every
    // round, on their own row. ADR 0015 quotes these; change it with them.
    assert_eq!(
        measured,
        [
            [2, 1_920, 3_720, 1_920, 3_719, 2_040],
            [4, 1_020, 1_920, 1_020, 1_920, 1_140],
            [6, 720, 1_320, 720, 1_320, 840]
        ]
    );
}
