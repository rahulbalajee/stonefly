//! Tenant-owned probe profiles: a built-in kind's probing with the tenant's own check
//! severities. Names and descriptions, overrides kept only where they differ from a kind's
//! default, updates that change judgement only, and what an update changed for the audit.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::collections::BTreeMap;

use stonefly_domain::identity::{Permission, Role, TenantId};
use stonefly_domain::monitoring::{
    NamedProbeProfile, NewProbeProfile, ProbeProfileChanges, ProbeProfileDescription,
    ProbeProfileId, ProbeProfileName, SeverityChange, StoredProbeProfile, parse_check_severities,
};
use stonefly_domain::probe::{CheckKind, CheckSeverities, ProbeProfile, ProfileKind, Severity};
use uuid::Uuid;

fn tenant() -> TenantId {
    TenantId::from_uuid(Uuid::from_u128(1))
}

fn severities(entries: &[(CheckKind, Severity)]) -> CheckSeverities {
    CheckSeverities::new(entries.iter().copied().collect::<BTreeMap<_, _>>())
}

fn wall_clock(overrides: &[(CheckKind, Severity)]) -> NamedProbeProfile {
    NamedProbeProfile::new(NewProbeProfile {
        id: ProbeProfileId::from_uuid(Uuid::from_u128(30)),
        tenant_id: tenant(),
        name: ProbeProfileName::parse("Wall clock").unwrap(),
        description: ProbeProfileDescription::parse("For streams timed by the clock").unwrap(),
        kind: ProfileKind::Full,
        check_severities: severities(overrides),
    })
}

#[test]
fn names_and_descriptions_follow_their_rules() {
    assert_eq!(
        ProbeProfileName::parse("  Wall clock ").unwrap().as_str(),
        "Wall clock"
    );
    for bad in ["", "   ", &"x".repeat(101), "two\nlines"] {
        let err = ProbeProfileName::parse(bad).unwrap_err();
        assert_eq!(err.field, "name", "{bad:?}");
    }
    assert_eq!(
        ProbeProfileName::parse(&"x".repeat(100))
            .unwrap()
            .as_str()
            .len(),
        100
    );

    assert_eq!(ProbeProfileDescription::parse("  ").unwrap().as_str(), "");
    assert_eq!(
        ProbeProfileDescription::parse(&"é".repeat(500))
            .unwrap()
            .as_str()
            .chars()
            .count(),
        500
    );
    for bad in [&"x".repeat(501), "tab\there"] {
        let err = ProbeProfileDescription::parse(bad).unwrap_err();
        assert_eq!(err.field, "description", "{bad:?}");
    }
}

#[test]
fn a_tenants_profile_keeps_only_the_severities_that_differ_from_the_defaults() {
    let profile = wall_clock(&[
        (CheckKind::TimestampsAhead, Severity::Degraded),
        // Equal to the defaults: dropped, not refused.
        (CheckKind::ManifestUnreachable, Severity::Down),
        (CheckKind::CadenceIrregular, Severity::Advisory),
    ]);

    assert_eq!(
        profile.check_severities(),
        &severities(&[(CheckKind::TimestampsAhead, Severity::Degraded)])
    );
    assert_eq!(
        profile.check_severities().of(CheckKind::TimestampsAhead),
        Severity::Degraded
    );
    assert_eq!(
        profile
            .check_severities()
            .of(CheckKind::ManifestUnreachable),
        Severity::Down
    );
    assert_eq!(profile.tenant_id(), Some(tenant()));
    assert!(!profile.is_builtin());
    assert_eq!(profile.version(), 1);
    assert_eq!(profile.kind(), ProfileKind::Full);
    assert_eq!(profile.name().as_str(), "Wall clock");
    assert_eq!(
        profile.description().as_str(),
        "For streams timed by the clock"
    );
    // It probes as its kind's built-in does.
    assert_eq!(profile.profile(), ProbeProfile::builtin(ProfileKind::Full));
}

#[test]
fn the_built_ins_judge_by_the_defaults_at_their_first_version() {
    for builtin in NamedProbeProfile::builtins() {
        assert_eq!(builtin.check_severities(), CheckSeverities::defaults());
        assert_eq!(builtin.version(), 1);
        assert!(builtin.is_builtin());
        assert_eq!(builtin.name().as_str(), builtin.kind().as_str());
    }
}

#[test]
fn an_update_changes_judgement_only_and_moves_the_version_once() {
    let profile = wall_clock(&[(CheckKind::TimestampsAhead, Severity::Degraded)]);

    // Nothing that differs: no new version.
    assert_eq!(profile.apply(ProbeProfileChanges::default()), None);
    let same = ProbeProfileChanges {
        name: Some(ProbeProfileName::parse("Wall clock").unwrap()),
        description: Some(
            ProbeProfileDescription::parse("For streams timed by the clock").unwrap(),
        ),
        // The same effective severities, spelled with a default.
        check_severities: Some(severities(&[
            (CheckKind::TimestampsAhead, Severity::Degraded),
            (CheckKind::StreamEnded, Severity::Down),
        ])),
    };
    assert_eq!(profile.apply(same), None);

    let renamed = profile
        .apply(ProbeProfileChanges {
            name: Some(ProbeProfileName::parse("Clocked").unwrap()),
            ..ProbeProfileChanges::default()
        })
        .unwrap();
    assert_eq!(renamed.name().as_str(), "Clocked");
    assert_eq!(renamed.version(), 2);
    assert_eq!(renamed.check_severities(), profile.check_severities());

    let demoted = renamed
        .apply(ProbeProfileChanges {
            description: Some(ProbeProfileDescription::parse("").unwrap()),
            check_severities: Some(severities(&[
                (CheckKind::ManifestUnreachable, Severity::Advisory),
                (CheckKind::CadenceIrregular, Severity::Advisory),
            ])),
            ..ProbeProfileChanges::default()
        })
        .unwrap();
    assert_eq!(demoted.version(), 3);
    assert_eq!(demoted.description().as_str(), "");
    assert_eq!(
        demoted.check_severities(),
        &severities(&[(CheckKind::ManifestUnreachable, Severity::Advisory)])
    );
    // Never the kind, the owner or the id.
    assert_eq!(demoted.kind(), profile.kind());
    assert_eq!(demoted.tenant_id(), profile.tenant_id());
    assert_eq!(demoted.id(), profile.id());

    // What changed, by kind, with the severities in force before and after.
    assert_eq!(
        renamed.severity_changes(&demoted),
        [
            SeverityChange {
                kind: CheckKind::ManifestUnreachable,
                before: Severity::Down,
                after: Severity::Advisory,
            },
            SeverityChange {
                kind: CheckKind::TimestampsAhead,
                before: Severity::Degraded,
                after: Severity::Advisory,
            },
        ]
    );
    assert_eq!(profile.severity_changes(&renamed), []);
}

#[test]
fn a_stored_profile_reads_back_as_it_was_written() {
    let profile = wall_clock(&[(CheckKind::LatencyHigh, Severity::Degraded)]);
    let restored = NamedProbeProfile::restore(StoredProbeProfile {
        id: profile.id(),
        tenant_id: profile.tenant_id(),
        name: profile.name().clone(),
        description: profile.description().clone(),
        kind: profile.kind(),
        builtin: false,
        check_severities: profile.check_severities().clone(),
        version: profile.version(),
    });
    assert_eq!(restored, profile);
}

#[test]
fn check_severities_name_known_kinds_only() {
    let parsed = parse_check_severities([
        ("timestamps_ahead", Severity::Degraded),
        ("manifest_unreachable", Severity::Advisory),
    ])
    .unwrap();
    assert_eq!(
        parsed,
        severities(&[
            (CheckKind::TimestampsAhead, Severity::Degraded),
            (CheckKind::ManifestUnreachable, Severity::Advisory),
        ])
    );
    for unknown in ["black_frame", "Timestamps_Ahead", ""] {
        let err = parse_check_severities([(unknown, Severity::Down)]).unwrap_err();
        assert_eq!(err.field, "check_severities");
        // The caller's key is never quoted back.
        if !unknown.is_empty() {
            assert!(!err.reason.contains(unknown), "{err}");
        }
    }
    assert_eq!(
        parse_check_severities(std::iter::empty()).unwrap(),
        CheckSeverities::default()
    );
}

#[test]
fn writing_probe_profiles_is_an_operators_permission() {
    let write = Permission::ProbeProfilesWrite;
    assert_eq!(write.as_str(), "probe_profiles:write");
    assert!(!Role::Viewer.grants(write));
    assert!(Role::Operator.grants(write));
    assert!(Role::Admin.grants(write));
    // Granted exactly as auth profiles are written.
    for role in [Role::Viewer, Role::Operator, Role::Admin] {
        assert_eq!(
            role.grants(write),
            role.grants(Permission::AuthProfilesWrite),
            "{role}"
        );
    }
}

#[test]
fn every_check_kind_is_described_on_one_line_and_none_alike() {
    let mut seen = std::collections::BTreeSet::new();
    for kind in CheckKind::ALL {
        let description = kind.description();
        assert!(
            description.ends_with('.') && !description.contains('\n'),
            "{kind}: {description:?}"
        );
        assert!(
            (20..=300).contains(&description.len()),
            "{kind}: {description:?}"
        );
        assert!(seen.insert(description), "{kind} shares its description");
    }
}
