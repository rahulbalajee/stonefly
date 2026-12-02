//! The hysteresis state machine of one alert rule on one channel (ADR 0018).
//!
//! Deterministic cases first, then the properties the probe rules taught (review checklist):
//!
//! - an incident never opens before `open_after` of continuous truth, and never resolves (as
//!   recovered) before `resolve_after` of continuous falsity;
//! - unknown never opens or resolves an incident;
//! - one incident per episode however the condition flaps;
//! - batching never changes the transitions: readings judged one at a time with the clock
//!   ticking between them, or several at once, give the same transitions.
//!
//! `PROPTEST_CASES` raises every property's case count for a soak run.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;
use stonefly_domain::alerting::{
    AlertState, Hold, IncidentId, OpenIncident, Phase, Reading, Resolution, Transition, Unjudged,
};
use uuid::Uuid;

fn config(cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(cases);
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn t(seconds: f64) -> Timestamp {
    Timestamp::constant(1_800_000_000, 0)
        .checked_add(SignedDuration::from_secs_f64(seconds))
        .unwrap()
}

fn hold(open: i64, resolve: i64) -> Hold {
    Hold::from_seconds(open, resolve).unwrap()
}

/// Incident ids 1, 2, 3 and so on.
#[derive(Default)]
struct Ids(u128);

impl Ids {
    fn mint(&mut self) -> impl FnMut() -> IncidentId + '_ {
        || {
            self.0 += 1;
            IncidentId::from_uuid(Uuid::from_u128(self.0))
        }
    }
}

fn id(n: u128) -> IncidentId {
    IncidentId::from_uuid(Uuid::from_u128(n))
}

/// A rule's state on a channel with its hold and its own incident ids, for the cases below.
struct Rule {
    state: AlertState,
    hold: Hold,
    ids: Ids,
}

impl Rule {
    fn new(open: i64, resolve: i64) -> Self {
        Self {
            state: AlertState::new(),
            hold: hold(open, resolve),
            ids: Ids::default(),
        }
    }

    fn read(&mut self, at: f64, reading: Reading) -> Vec<Transition> {
        let hold = self.hold;
        self.state.read(t(at), reading, hold, &mut self.ids.mint())
    }

    fn advance(&mut self, to: f64) -> Option<Transition> {
        let hold = self.hold;
        self.state.advance(t(to), hold, &mut self.ids.mint())
    }
}

fn opened(n: u128, at: f64) -> Transition {
    Transition::Opened {
        incident: id(n),
        at: t(at),
    }
}

fn resolved(n: u128, at: f64, resolution: Resolution) -> Transition {
    Transition::Resolved {
        incident: id(n),
        at: t(at),
        resolution,
    }
}

// --- deterministic cases ----------------------------------------------------------------------

#[test]
fn an_incident_opens_once_the_condition_held_for_open_after() {
    let mut rule = Rule::new(10, 60);
    assert_eq!(rule.read(0.0, Reading::True), []);
    assert_eq!(rule.state.phase(), Phase::Pending { since: t(0.0) });
    assert_eq!(rule.state.due(rule.hold), Some(t(10.0)));
    assert_eq!(rule.advance(9.999), None);
    assert_eq!(
        rule.read(5.0, Reading::True),
        [],
        "true again keeps the start"
    );
    assert_eq!(rule.advance(10.0), Some(opened(1, 10.0)));
    assert_eq!(
        rule.state.open_incident(),
        Some(OpenIncident {
            id: id(1),
            opened_at: t(10.0)
        })
    );
    assert_eq!(rule.state.due(rule.hold), None);
}

#[test]
fn an_open_stamps_the_end_of_the_hold_not_the_moment_someone_looked() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    assert_eq!(rule.advance(37.5), Some(opened(1, 10.0)));
    assert_eq!(rule.state.as_of(), Some(t(37.5)));
}

#[test]
fn a_break_before_the_hold_ends_drops_it() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    assert_eq!(rule.read(9.0, Reading::False), []);
    assert_eq!(rule.state.phase(), Phase::Idle);
    assert_eq!(rule.advance(100.0), None);
    // The next spell counts from its own start.
    rule.read(100.0, Reading::True);
    assert_eq!(rule.advance(109.0), None);
    assert_eq!(rule.advance(110.0), Some(opened(1, 110.0)));
}

#[test]
fn a_reading_at_the_end_of_the_hold_comes_after_it() {
    // True for exactly open_after counts: the hold ends first, then the reading applies.
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    assert_eq!(rule.read(10.0, Reading::False), [opened(1, 10.0)]);
    assert!(matches!(rule.state.phase(), Phase::Recovering { since, .. } if since == t(10.0)));
}

#[test]
fn an_incident_resolves_once_the_condition_stayed_false_for_resolve_after() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    rule.advance(10.0);
    assert_eq!(rule.read(20.0, Reading::False), []);
    assert_eq!(rule.state.due(rule.hold), Some(t(80.0)));
    assert_eq!(rule.advance(79.0), None);
    assert_eq!(
        rule.advance(80.0),
        Some(resolved(1, 80.0, Resolution::Recovered))
    );
    assert_eq!(rule.state.phase(), Phase::Idle);
}

#[test]
fn a_flap_inside_resolve_after_keeps_the_same_incident() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    rule.advance(10.0);
    rule.read(20.0, Reading::False);
    assert_eq!(rule.read(50.0, Reading::True), []);
    assert!(matches!(rule.state.phase(), Phase::Firing { incident, .. } if incident.id == id(1)));
    rule.read(60.0, Reading::False);
    assert_eq!(
        rule.advance(119.0),
        None,
        "the resolve counts from the last break"
    );
    assert_eq!(
        rule.advance(120.0),
        Some(resolved(1, 120.0, Resolution::Recovered))
    );
}

#[test]
fn unknown_never_opens_and_the_hold_starts_again_after_it() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    assert_eq!(rule.read(5.0, Reading::Unknown), []);
    assert_eq!(rule.advance(1000.0), None, "a blind monitor never opens");
    rule.read(1000.0, Reading::True);
    assert_eq!(rule.advance(1009.0), None);
    assert_eq!(rule.advance(1010.0), Some(opened(1, 1010.0)));
}

#[test]
fn unknown_holds_an_open_incident_and_says_so_once() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    rule.advance(10.0);
    let blind = Transition::Blind {
        incident: id(1),
        at: t(30.0),
    };
    assert_eq!(rule.read(30.0, Reading::Unknown), [blind]);
    assert_eq!(
        rule.read(40.0, Reading::Unknown),
        [],
        "one blind event per spell"
    );
    assert!(matches!(
        rule.state.phase(),
        Phase::Firing { blind_since: Some(since), .. } if since == t(30.0)
    ));
    assert_eq!(rule.advance(5000.0), None, "a blind monitor never resolves");
    rule.read(5000.0, Reading::False);
    assert_eq!(
        rule.advance(5060.0),
        Some(resolved(1, 5060.0, Resolution::Recovered))
    );
}

#[test]
fn unknown_while_recovering_starts_the_resolve_again() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    rule.advance(10.0);
    rule.read(20.0, Reading::False);
    let blind = Transition::Blind {
        incident: id(1),
        at: t(70.0),
    };
    assert_eq!(rule.read(70.0, Reading::Unknown), [blind]);
    rule.read(75.0, Reading::False);
    assert_eq!(
        rule.advance(134.0),
        None,
        "the resolve before the blind spell is void"
    );
    assert_eq!(
        rule.advance(135.0),
        Some(resolved(1, 135.0, Resolution::Recovered))
    );
}

#[test]
fn zero_holds_act_on_the_reading_itself() {
    let mut rule = Rule::new(0, 0);
    assert_eq!(rule.read(0.0, Reading::True), [opened(1, 0.0)]);
    assert_eq!(
        rule.read(1.0, Reading::False),
        [resolved(1, 1.0, Resolution::Recovered)]
    );
    assert_eq!(rule.read(1.0, Reading::Unknown), []);
}

#[test]
fn unjudged_ends_a_hold_and_resolves_an_open_incident_at_once() {
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    assert_eq!(rule.read(5.0, Reading::Unjudged(Unjudged::OffSchedule)), []);
    assert_eq!(rule.state.phase(), Phase::Idle);
    rule.read(10.0, Reading::True);
    rule.advance(20.0);
    for (unjudged, resolution) in [
        (Unjudged::OffSchedule, Resolution::ScheduleEnded),
        (Unjudged::StreamDeleted, Resolution::StreamDeleted),
        (Unjudged::StreamPaused, Resolution::StreamPaused),
        (Unjudged::RuleChanged, Resolution::RuleChanged),
    ] {
        let mut firing = Rule::new(10, 60);
        firing.read(0.0, Reading::True);
        firing.advance(10.0);
        assert_eq!(
            firing.read(30.0, Reading::Unjudged(unjudged)),
            [resolved(1, 30.0, resolution)]
        );
        assert_eq!(firing.read(31.0, Reading::Unjudged(unjudged)), []);
        assert_eq!(firing.state.phase(), Phase::Idle);
    }
    // While recovering too.
    rule.read(30.0, Reading::False);
    assert_eq!(
        rule.read(40.0, Reading::Unjudged(Unjudged::RuleChanged)),
        [resolved(1, 40.0, Resolution::RuleChanged)]
    );
}

#[test]
fn a_late_reading_applies_where_the_state_stands() {
    // The engine advanced to 100 before ingestion delivered a reading made at 50: it cannot
    // undo the open at 10, and its recovery counts from 100, not from 50.
    let mut rule = Rule::new(10, 60);
    rule.read(0.0, Reading::True);
    assert_eq!(rule.advance(100.0), Some(opened(1, 10.0)));
    assert_eq!(rule.read(50.0, Reading::False), []);
    assert!(matches!(rule.state.phase(), Phase::Recovering { since, .. } if since == t(100.0)));
    assert_eq!(rule.advance(159.0), None);
    assert_eq!(
        rule.advance(160.0),
        Some(resolved(1, 160.0, Resolution::Recovered))
    );
    // And a later open is never stamped before the resolve it follows.
    assert_eq!(rule.advance(200.0), None);
    rule.read(150.0, Reading::True);
    assert_eq!(rule.advance(210.0), Some(opened(2, 210.0)));
}

#[test]
fn a_restored_state_carries_on() {
    let incident = OpenIncident {
        id: id(7),
        opened_at: t(10.0),
    };
    let mut state = AlertState::restore(
        Phase::Recovering {
            incident,
            since: t(20.0),
        },
        Some(t(25.0)),
    );
    let mut ids = Ids::default();
    assert_eq!(
        state.advance(t(80.0), hold(10, 60), &mut ids.mint()),
        Some(Transition::Resolved {
            incident: id(7),
            at: t(80.0),
            resolution: Resolution::Recovered
        })
    );
    assert_eq!(AlertState::default(), AlertState::new());
}

// --- properties --------------------------------------------------------------------------------

/// A reading, as the generators draw it.
fn reading() -> impl Strategy<Value = Reading> {
    prop_oneof![
        4 => Just(Reading::True),
        4 => Just(Reading::False),
        1 => Just(Reading::Unknown),
        1 => prop::sample::select(vec![
            Unjudged::OffSchedule,
            Unjudged::StreamDeleted,
            Unjudged::StreamPaused,
            Unjudged::RuleChanged,
        ])
        .prop_map(Reading::Unjudged),
    ]
}

/// Readings at increasing instants: each a gap of 1 ms to 40 s after the one before.
fn timeline() -> impl Strategy<Value = Vec<(f64, Reading)>> {
    prop::collection::vec((1..40_000_u32, reading()), 1..80).prop_map(|steps| {
        let mut at = 0.0;
        steps
            .into_iter()
            .map(|(gap_ms, reading)| {
                at += f64::from(gap_ms) / 1000.0;
                (at, reading)
            })
            .collect()
    })
}

fn holds() -> impl Strategy<Value = Hold> {
    (0..=30_i64, 0..=120_i64).prop_map(|(open, resolve)| hold(open, resolve))
}

/// Every transition of `timeline`, judged reading by reading with the engine's clock ticking
/// every `tick` seconds in between, and finally advanced to `end`.
fn run_ticking(timeline: &[(f64, Reading)], hold: Hold, tick: f64, end: f64) -> Vec<Transition> {
    let mut state = AlertState::new();
    let mut ids = Ids::default();
    let mut out = Vec::new();
    let mut clock = 0.0;
    for &(at, reading) in timeline {
        while clock + tick < at {
            clock += tick;
            out.extend(state.advance(t(clock), hold, &mut ids.mint()));
        }
        out.extend(state.read(t(at), reading, hold, &mut ids.mint()));
        clock = at;
    }
    out.extend(state.advance(t(end), hold, &mut ids.mint()));
    out
}

/// The same, with no tick between readings: all of them judged at once, as one batch.
fn run_batched(timeline: &[(f64, Reading)], hold: Hold, end: f64) -> Vec<Transition> {
    let mut state = AlertState::new();
    let mut ids = Ids::default();
    let mut out: Vec<Transition> = timeline
        .iter()
        .flat_map(|&(at, reading)| state.read(t(at), reading, hold, &mut ids.mint()))
        .collect();
    out.extend(state.advance(t(end), hold, &mut ids.mint()));
    out
}

/// The reading in force at `at`: the newest made at or before it.
fn in_force(timeline: &[(f64, Reading)], at: f64) -> Option<Reading> {
    timeline
        .iter()
        .rev()
        .find(|(when, _)| *when <= at)
        .map(|(_, reading)| *reading)
}

/// Whether every reading in force during `[from, to)` is `wanted`: the one in force at `from`
/// and every one made after it, before `to`. Instants are compared to a microsecond, well
/// inside the timeline's shortest gap, since they went through floating point.
fn held(timeline: &[(f64, Reading)], from: f64, to: f64, wanted: Reading) -> bool {
    let (from, to) = (from + 1e-6, to - 1e-6);
    in_force(timeline, from) == Some(wanted)
        && timeline
            .iter()
            .filter(|(when, _)| *when > from && *when < to)
            .all(|(_, reading)| *reading == wanted)
}

fn seconds_of(at: Timestamp) -> f64 {
    at.duration_since(t(0.0)).as_secs_f64()
}

proptest! {
    #![proptest_config(config(512))]

    #[test]
    fn never_opens_before_open_after_of_continuous_truth(timeline in timeline(), hold in holds()) {
        let end = timeline.last().unwrap().0 + 200.0;
        let open_after = hold.open_after().as_secs_f64();
        for transition in run_ticking(&timeline, hold, 1.0, end) {
            if let Transition::Opened { at, .. } = transition {
                let at = seconds_of(at);
                if open_after > 0.0 {
                    prop_assert!(
                        held(&timeline, at - open_after, at, Reading::True),
                        "opened at {at} without {open_after} s of truth: {timeline:?}"
                    );
                } else {
                    prop_assert_eq!(in_force(&timeline, at + 1e-6), Some(Reading::True));
                }
            }
        }
    }

    #[test]
    fn never_resolves_before_resolve_after_of_continuous_falsity(
        timeline in timeline(),
        hold in holds(),
    ) {
        let end = timeline.last().unwrap().0 + 200.0;
        let resolve_after = hold.resolve_after().as_secs_f64();
        for transition in run_ticking(&timeline, hold, 1.0, end) {
            if let Transition::Resolved { at, resolution, .. } = transition {
                let at = seconds_of(at);
                match resolution {
                    Resolution::Recovered if resolve_after > 0.0 => prop_assert!(
                        held(&timeline, at - resolve_after, at, Reading::False),
                        "resolved at {at} without {resolve_after} s of falsity: {timeline:?}"
                    ),
                    Resolution::Recovered => {
                        prop_assert_eq!(in_force(&timeline, at + 1e-6), Some(Reading::False));
                    }
                    // Anything else closes at the reading that withdrew the rule.
                    Resolution::ScheduleEnded
                    | Resolution::StreamDeleted
                    | Resolution::StreamPaused
                    | Resolution::RuleChanged => prop_assert!(
                        timeline.iter().any(|(when, reading)| (*when - at).abs() < 1e-6
                            && matches!(reading, Reading::Unjudged(why) if why.resolution() == resolution)),
                        "resolved {resolution:?} at {at} with no reading withdrawing the rule"
                    ),
                }
            }
        }
    }

    #[test]
    fn unknown_never_opens_or_resolves_an_incident(
        timeline in timeline(),
        hold in holds(),
        blind_for in 1.0..100_000.0_f64,
    ) {
        // Whatever came before, once the monitor goes blind nothing opens or resolves until it
        // sees again, however long it stays blind.
        let mut state = AlertState::new();
        let mut ids = Ids::default();
        for &(at, reading) in &timeline {
            state.read(t(at), reading, hold, &mut ids.mint());
        }
        let at = timeline.last().unwrap().0 + 0.5;
        state.advance(t(at), hold, &mut ids.mint());
        let before = state.open_incident();
        let blind = state.read(t(at), Reading::Unknown, hold, &mut ids.mint());
        prop_assert!(blind.iter().all(|transition| matches!(transition, Transition::Blind { .. })), "{blind:?}");
        prop_assert_eq!(state.advance(t(at + blind_for), hold, &mut ids.mint()), None);
        prop_assert_eq!(state.open_incident(), before);
    }

    #[test]
    fn opens_and_resolves_alternate_on_one_incident_at_a_time(timeline in timeline(), hold in holds()) {
        let end = timeline.last().unwrap().0 + 200.0;
        let mut open: Option<IncidentId> = None;
        let mut seen = Vec::new();
        let mut last = t(0.0);
        for transition in run_ticking(&timeline, hold, 1.0, end) {
            let at = match transition {
                Transition::Opened { incident, at } => {
                    prop_assert_eq!(open, None, "opened {} while {:?} was open", incident, open);
                    prop_assert!(!seen.contains(&incident), "incident id {} reused", incident);
                    seen.push(incident);
                    open = Some(incident);
                    at
                }
                Transition::Blind { incident, at } => {
                    prop_assert_eq!(open, Some(incident));
                    at
                }
                Transition::Resolved { incident, at, .. } => {
                    prop_assert_eq!(open, Some(incident));
                    open = None;
                    at
                }
            };
            prop_assert!(at >= last, "transitions out of order: {:?} after {}", transition, last);
            last = at;
        }
    }

    #[test]
    fn batching_never_changes_the_transitions(
        timeline in timeline(),
        hold in holds(),
        tick in prop::sample::select(vec![0.25, 1.0, 2.0, 7.5]),
    ) {
        let end = timeline.last().unwrap().0 + 200.0;
        prop_assert_eq!(run_ticking(&timeline, hold, tick, end), run_batched(&timeline, hold, end));
    }

    #[test]
    fn one_incident_per_episode_however_the_condition_flaps(
        hold in (1..=30_i64, 2..=120_i64).prop_map(|(open, resolve)| hold(open, resolve)),
        first_true in 0.0..60.0_f64,
        flaps in prop::collection::vec((0.0..1.0_f64, 0.01..120.0_f64, any::<bool>()), 0..40),
        tail in 0.0..60.0_f64,
    ) {
        // True for at least open_after, then any number of spells: false ones each shorter
        // than resolve_after, true and unknown ones of any length, readings repeated inside a
        // spell; then false for longer than resolve_after.
        let open_after = hold.open_after().as_secs_f64();
        let resolve_after = hold.resolve_after().as_secs_f64();
        let mut timeline = vec![(0.0, Reading::True)];
        let mut at = open_after + first_true;
        timeline.push((at, Reading::True));
        for (share, length, blind) in flaps {
            at += 0.001;
            timeline.push((at, Reading::False));
            at += share * resolve_after * 0.99;
            timeline.push((at.max(timeline.last().unwrap().0 + 0.001), if blind { Reading::Unknown } else { Reading::True }));
            at = timeline.last().unwrap().0 + length;
            timeline.push((at, if blind { Reading::Unknown } else { Reading::True }));
        }
        at += 0.001;
        timeline.push((at, Reading::False));
        let end = at + resolve_after + tail;
        let transitions = run_ticking(&timeline, hold, 1.0, end);
        let opens = transitions.iter().filter(|transition| matches!(transition, Transition::Opened { .. })).count();
        let resolves = transitions.iter().filter(|transition| matches!(transition, Transition::Resolved { .. })).count();
        prop_assert_eq!((opens, resolves), (1, 1), "{:?}", transitions);
        let recovered = matches!(
            transitions.last(),
            Some(Transition::Resolved { resolution: Resolution::Recovered, .. })
        );
        prop_assert!(recovered, "{:?}", transitions.last());
    }
}
