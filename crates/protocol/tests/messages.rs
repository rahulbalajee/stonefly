//! The agent protocol's messages as they travel: insta snapshots of each message's JSON make
//! every change of the wire format visible in review, frozen payloads of earlier versions must
//! keep decoding, and conversions to and from the domain lose nothing the checks read.

#![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

use std::net::{IpAddr, Ipv4Addr};

use jiff::{SignedDuration, Timestamp};
use secrecy::ExposeSecret;
use stonefly_domain::agents::Capabilities as DomainCapabilities;
use stonefly_domain::monitoring::{CredentialKind, SourceKind, StreamFormat};
use stonefly_domain::probe as domain;
use stonefly_protocol::MAX_REQUEST_BYTES;
use stonefly_protocol::{
    Assignment, AssignmentsResponse, BatchReceipt, Capabilities, Credential, DeregisterRequest,
    EndpointReport, Failure, FailureKind, FencedEndpoint, Header, LadderOutcome, LadderRead,
    ObservationBatch, PROTOCOL_VERSION, Poll, ProbeSettings, ProbeTestFindings, ProbeTestJob,
    ProbeTestOutcome, ProbeTestResult, Problem, ReadOutcome, RegisterRequest, RegisterResponse,
    RenditionRead, RenditionSelection, RenditionSummary, RequestRecord, Sample, SampleOutcome,
    Sampling, SecretValue, Snapshot, Source, SpecWarning, StaleGeneration, TimelineBreak,
};
use uuid::Uuid;

fn at(raw: &str) -> Timestamp {
    raw.parse().unwrap()
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn request() -> RequestRecord {
    RequestRecord {
        url: "https://cdn.example.com/live/720p.m3u8?token=REDACTED".to_owned(),
        status: Some(200),
        server_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))),
        time_to_first_byte: Some(SignedDuration::from_millis(42)),
        elapsed: SignedDuration::from_millis(57),
        bytes: 812,
        headers: vec![
            Header {
                name: "age".to_owned(),
                value: "3".to_owned(),
            },
            Header {
                name: "x-cache".to_owned(),
                value: "Hit from cloudfront".to_owned(),
            },
        ],
        redirects: Vec::new(),
    }
}

fn snapshot() -> Snapshot {
    Snapshot {
        target_duration: SignedDuration::from_secs(6),
        newest_sequence: 1042,
        segment_count: 5,
        newest_segment_duration: SignedDuration::from_millis(6006),
        newest_segment_start: Some(at("2026-11-24T10:00:00.5Z")),
        mean_segment_duration: SignedDuration::from_millis(6006),
        cadence_spread: Some(SignedDuration::ZERO),
        ended: false,
        gaps: None,
        timeline_breaks: vec![TimelineBreak {
            sequence: 1040,
            timestamp_jump: Some(SignedDuration::from_millis(-30_000)),
        }],
        timeline_breaks_known_from: 1039,
        spec_warnings: vec![SpecWarning {
            line: Some(7),
            message: "EXTINF 6.6 rounds above the target duration 6".to_owned(),
            code: Some("segment_exceeds_target".to_owned()),
        }],
        longest_segment_duration: Some(SignedDuration::from_millis(6173)),
        skipped_segments: Some(0),
    }
}

fn batch() -> ObservationBatch {
    ObservationBatch {
        agent_id: id(0xa1),
        batch_id: id(0xb1),
        reports: vec![EndpointReport {
            endpoint_id: id(0xe1),
            generation: 3,
            clock_offset: Some(SignedDuration::from_millis(-12)),
            polls: vec![Poll {
                ladder: Some(LadderRead {
                    started_at: at("2026-11-24T10:00:10Z"),
                    outcome: LadderOutcome::Ok {
                        renditions: vec!["720p.m3u8".to_owned(), "360p.m3u8".to_owned()],
                        spec_warnings: Vec::new(),
                    },
                    request: Some(request()),
                }),
                renditions: vec![
                    RenditionRead {
                        rendition: "720p.m3u8".to_owned(),
                        started_at: at("2026-11-24T10:00:10.1Z"),
                        elapsed: SignedDuration::from_millis(57),
                        outcome: ReadOutcome::Ok(snapshot()),
                        request: Some(request()),
                    },
                    RenditionRead {
                        rendition: "360p.m3u8".to_owned(),
                        started_at: at("2026-11-24T10:00:10.1Z"),
                        elapsed: SignedDuration::from_secs(5),
                        outcome: ReadOutcome::Failed(Failure {
                            kind: FailureKind::Timeout,
                            status: None,
                            detail: "no first byte in 5 s".to_owned(),
                        }),
                        request: None,
                    },
                ],
            }],
            samples: vec![
                Sample {
                    rendition: "720p.m3u8".to_owned(),
                    sequence: 1042,
                    started_at: at("2026-11-24T10:00:10.2Z"),
                    segment_duration: SignedDuration::from_millis(6006),
                    outcome: SampleOutcome::Downloaded {
                        time_to_first_byte: SignedDuration::from_millis(80),
                        total: SignedDuration::from_millis(900),
                        bytes: 2_400_000,
                    },
                    request: Some(request()),
                },
                Sample {
                    rendition: "360p.m3u8".to_owned(),
                    sequence: 1041,
                    started_at: at("2026-11-24T10:00:10.3Z"),
                    segment_duration: SignedDuration::from_secs(6),
                    outcome: SampleOutcome::Failed(Failure {
                        kind: FailureKind::HttpStatus,
                        status: Some(404),
                        detail: String::new(),
                    }),
                    request: None,
                },
            ],
        }],
    }
}

fn assignment() -> Assignment {
    Assignment {
        endpoint_id: id(0xe1),
        channel_id: id(0xc1),
        generation: 3,
        config_version: "7f3a9c".to_owned(),
        format: "hls".to_owned(),
        source: Source::Static {
            url: "https://cdn.example.com/live/master.m3u8".to_owned(),
        },
        credential: Some(Credential::Static {
            headers: vec![(
                "x-token".to_owned(),
                SecretValue::from("header-secret".to_owned()),
            )],
            query_parameters: vec![("t".to_owned(), SecretValue::from("query-secret".to_owned()))],
            cookies: Vec::new(),
            bearer_token: None,
        }),
        allowed_hosts: vec!["cdn.example.com".to_owned()],
        probe: ProbeSettings {
            profile: "standard".to_owned(),
            renditions: RenditionSelection::All,
            sampling: Sampling::EachRenditionEvery {
                every: SignedDuration::from_mins(1),
            },
        },
    }
}

#[test]
fn the_protocol_version_is_one() {
    assert_eq!(PROTOCOL_VERSION, 1);
}

#[test]
fn every_message_has_a_reviewed_shape() {
    insta::assert_json_snapshot!(
        "register_request",
        RegisterRequest {
            name: "stonefly-agent-7d9f".to_owned(),
            agent_version: "0.1.0".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: Capabilities::from(&DomainCapabilities::all()),
        }
    );
    insta::assert_json_snapshot!(
        "register_response",
        RegisterResponse {
            agent_id: id(0xa1),
            region: "home".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            server_time: at("2026-11-24T10:00:00Z"),
            liveness_timeout: SignedDuration::from_secs(15),
        }
    );
    insta::assert_json_snapshot!(
        "deregister_request",
        DeregisterRequest { agent_id: id(0xa1) }
    );
    insta::assert_json_snapshot!(
        "assignments_response",
        AssignmentsResponse {
            version: "4c1d2e0f9a8b7c6d".to_owned(),
            server_time: at("2026-11-24T10:00:00Z"),
            assignments: Some(vec![assignment()]),
            probe_tests: vec![ProbeTestJob {
                id: id(0xf1),
                format: "hls".to_owned(),
                source: Source::Static {
                    url: "https://cdn.example.com/live/master.m3u8".to_owned(),
                },
                credential: None,
                allowed_hosts: Vec::new(),
                deadline: at("2026-11-24T10:00:30Z"),
            }],
        }
    );
    insta::assert_json_snapshot!("observation_batch", batch());
    insta::assert_json_snapshot!(
        "batch_receipt",
        BatchReceipt {
            stored: vec![id(0xe1)],
            duplicates: vec![id(0xe2)],
            refused_too_old: 2,
            refused_too_new: 0,
        }
    );
    insta::assert_json_snapshot!(
        "stale_generation",
        StaleGeneration::new(
            vec![FencedEndpoint {
                endpoint_id: id(0xe3),
                current_generation: Some(4),
            }],
            BatchReceipt {
                stored: vec![id(0xe1)],
                duplicates: Vec::new(),
                refused_too_old: 0,
                refused_too_new: 0,
            },
        )
    );
    insta::assert_json_snapshot!(
        "probe_test_result",
        ProbeTestResult {
            started_at: at("2026-11-24T10:00:01Z"),
            requests: vec![request()],
            outcome: ProbeTestOutcome::Ok(ProbeTestFindings {
                manifest: "ladder".to_owned(),
                renditions: vec![RenditionSummary {
                    key: "720p.m3u8".to_owned(),
                    bandwidth: Some(3_000_000),
                    resolution: Some("1280x720".to_owned()),
                    codecs: Some("avc1.64001f,mp4a.40.2".to_owned()),
                }],
                target_duration: Some(SignedDuration::from_secs(6)),
                live: Some(true),
                program_date_time: Some(true),
                encryption: Some("none".to_owned()),
                diagnostics: Vec::new(),
                notes: Vec::new(),
            }),
        }
    );
    insta::assert_json_snapshot!(
        "problem",
        Problem::new(401, "unauthenticated", "a valid agent token is required")
    );
}

#[test]
fn secrets_travel_in_the_message_but_never_print() {
    let assignment = assignment();
    let json = serde_json::to_string(&assignment).unwrap();
    assert!(json.contains("header-secret"), "{json}");
    let debug = format!("{assignment:?}");
    assert!(!debug.contains("header-secret"), "{debug}");
    assert!(!debug.contains("query-secret"), "{debug}");
    let back: Assignment = serde_json::from_str(&json).unwrap();
    let Some(Credential::Static { headers, .. }) = back.credential else {
        panic!("credential lost");
    };
    assert_eq!(headers[0].1.expose_secret(), "header-secret");
}

/// Payloads exactly as version 1 agents and servers send them, frozen. A later version must
/// still decode every one of them (add fields with defaults, never rename or remove), or an
/// agent and a server of neighbouring releases stop understanding each other mid-rollout.
#[test]
fn frozen_version_one_payloads_still_decode() {
    let register: RegisterRequest =
        serde_json::from_str(include_str!("fixtures/v1/register_request.json")).unwrap();
    assert_eq!(register.protocol_version, 1);
    // The agent never names itself: an id it sends anyway is ignored, as any unknown field.
    let mut naming_itself: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/v1/register_request.json")).unwrap();
    naming_itself["agent_id"] = serde_json::json!("0190f5a2-7c1e-7000-8000-00000000a001");
    assert_eq!(
        serde_json::from_value::<RegisterRequest>(naming_itself).unwrap(),
        register
    );
    let assignments: AssignmentsResponse =
        serde_json::from_str(include_str!("fixtures/v1/assignments_response.json")).unwrap();
    assert_eq!(assignments.assignments.unwrap()[0].generation, 3);
    let batch: ObservationBatch =
        serde_json::from_str(include_str!("fixtures/v1/observation_batch.json")).unwrap();
    assert_eq!(batch.observation_count(), 4);
    let ReadOutcome::Ok(snapshot) = &batch.reports[0].polls[0].renditions[0].outcome else {
        panic!("the first read failed");
    };
    assert_eq!(snapshot.timeline_breaks[0].sequence, 1040);
    assert_eq!(snapshot.timeline_breaks_known_from, 1039);
    // A version 1 agent reports neither fact: the checks that need them read unknown.
    assert_eq!(snapshot.longest_segment_duration, None);
    assert_eq!(snapshot.skipped_segments, None);
    let domain = snapshot.to_domain();
    assert_eq!(domain.longest_segment_duration, None);
    assert_eq!(domain.skipped_segments, None);
    // Nor a code on its warnings: they are judged by spec_breach on a rendition and by
    // manifest_invalid on the ladder.
    let warning: SpecWarning =
        serde_json::from_str(r#"{"line": 7, "message": "EXT-X-VERSION twice"}"#).unwrap();
    assert_eq!(warning.code, None);
    let result: ProbeTestResult =
        serde_json::from_str(include_str!("fixtures/v1/probe_test_result.json")).unwrap();
    assert!(matches!(result.outcome, ProbeTestOutcome::Ok(_)));
    let deregister: DeregisterRequest =
        serde_json::from_str(include_str!("fixtures/v1/deregister_request.json")).unwrap();
    assert_eq!(
        deregister.agent_id,
        "0190f5a2-7c1e-7000-8000-00000000a001"
            .parse::<Uuid>()
            .unwrap()
    );
}

/// A newer peer may send fields this one does not know: they are ignored, not refused, so the
/// side upgraded first keeps working with the other.
#[test]
fn unknown_fields_from_a_newer_peer_are_ignored() {
    let mut value = serde_json::to_value(batch()).unwrap();
    value["added_later"] = serde_json::json!({ "anything": [1, 2] });
    value["reports"][0]["polls"][0]["renditions"][0]["added_later"] = serde_json::json!(true);
    let decoded: ObservationBatch = serde_json::from_value(value).unwrap();
    assert_eq!(decoded.observation_count(), 5);
}

#[test]
fn capabilities_keep_the_kinds_this_build_knows_and_list_the_rest() {
    let wire = Capabilities {
        source_kinds: vec!["static".to_owned(), "brightcove_playback".to_owned()],
        credential_kinds: vec!["static".to_owned()],
        formats: vec!["hls".to_owned(), "dash".to_owned()],
    };
    let (known, unknown) = wire.to_domain();
    assert!(known.source_kinds.contains(&SourceKind::Static));
    assert!(known.credential_kinds.contains(&CredentialKind::Static));
    assert!(known.formats.contains(&StreamFormat::Hls));
    assert_eq!(unknown, ["source kind brightcove_playback", "format dash"]);
}

#[test]
fn a_report_converts_to_the_domain_observations_the_checks_read() {
    let report = &batch().reports[0];
    let observations = report.observations().unwrap();
    assert_eq!(
        observations.clock_offset,
        Some(SignedDuration::from_millis(-12))
    );
    assert_eq!(observations.ladder_reads.len(), 1);
    assert_eq!(observations.rendition_reads.len(), 2);
    assert_eq!(observations.segment_samples.len(), 2);
    let domain::ReadOutcome::Ok(read) = &observations.rendition_reads[0].outcome else {
        panic!("first read failed");
    };
    assert_eq!(read.newest_sequence, 1042);
    assert_eq!(read.spec_warnings[0].line, Some(7));
    assert_eq!(
        read.spec_warnings[0].code.as_deref(),
        Some("segment_exceeds_target")
    );
    assert_eq!(
        read.longest_segment_duration,
        Some(SignedDuration::from_millis(6173))
    );
    assert_eq!(read.skipped_segments, Some(0));
    assert_eq!(
        read.timeline_breaks,
        [domain::TimelineBreak {
            sequence: 1040,
            timestamp_jump: Some(SignedDuration::from_secs(-30)),
        }]
    );
    assert_eq!(read.timeline_breaks_known_from, 1039);
    assert!(matches!(
        &observations.rendition_reads[1].outcome,
        domain::ReadOutcome::Failed(failure) if failure.kind == domain::FailureKind::Timeout
    ));
    assert!(matches!(
        &observations.segment_samples[1].outcome,
        domain::SampleOutcome::Failed(failure)
            if failure.kind == domain::FailureKind::HttpStatus(404)
    ));
}

#[test]
fn domain_reads_round_trip_through_the_wire() {
    let report = &batch().reports[0];
    let observations = report.observations().unwrap();
    let read = &observations.rendition_reads[0];
    let wire = RenditionRead::from_domain(read, None);
    let back = EndpointReport {
        polls: vec![Poll {
            ladder: None,
            renditions: vec![wire],
        }],
        samples: observations
            .segment_samples
            .iter()
            .map(|sample| Sample::from_domain(sample, None))
            .collect(),
        ..report.clone()
    }
    .observations()
    .unwrap();
    assert_eq!(&back.rendition_reads[0], read);
    assert_eq!(back.segment_samples, observations.segment_samples);
    let ladder = LadderRead::from_domain(&observations.ladder_reads[0], None);
    assert_eq!(
        ladder.to_domain().unwrap(),
        observations.ladder_reads[0].clone()
    );
}

#[test]
fn reports_that_break_the_domain_rules_are_refused_with_the_place_named() {
    let mut bad_key = batch().reports[0].clone();
    bad_key.polls[0].renditions[0].rendition = "bad\nkey".to_owned();
    let err = bad_key.observations().unwrap_err();
    assert_eq!(
        err.to_string(),
        "poll 1, rendition read 1: rendition must not contain control characters"
    );

    let mut no_status = batch().reports[0].clone();
    no_status.samples[1].outcome = SampleOutcome::Failed(Failure {
        kind: FailureKind::HttpStatus,
        status: None,
        detail: String::new(),
    });
    let err = no_status.observations().unwrap_err();
    assert_eq!(
        err.to_string(),
        "sample 2: an http_status failure needs its status"
    );
}

/// A second guard behind the agent's own: a key that holds a URL or a path token (an agent
/// built before keys left them out) is stored in the form an agent makes it now, the same in
/// the ladder's list, the read and the sample, so they still name one rendition.
#[test]
fn a_reported_key_holding_a_url_or_a_path_token_is_taken_without_it() {
    // Made up and split, so no secret scanner matches a literal.
    let jwt = concat!(
        "eyJ",
        "hbGciOiJIUzI1NiJ9",
        ".",
        "eyJ",
        "zdWIiOiJ0ZXN0In0",
        ".",
        "c2lnbmF0dXJlLW5vdC1yZWFs"
    );
    let leaked = format!("https://cdn.example.com/live/{jwt}/720p/index.m3u8");
    let mut report = batch().reports[0].clone();
    let Some(LadderOutcome::Ok { renditions, .. }) = report.polls[0]
        .ladder
        .as_mut()
        .map(|read| &mut read.outcome)
    else {
        panic!("the batch's first poll has no good ladder read");
    };
    renditions[0] = leaked.clone();
    report.polls[0].renditions[0].rendition = leaked;
    report.samples[0].rendition = format!("{jwt}/low.m3u8 (2)");
    let observations = report.observations().unwrap();
    let domain::LadderOutcome::Ok(ladder) = &observations.ladder_reads[0].outcome else {
        panic!("not a good ladder read");
    };
    assert_eq!(ladder.renditions[0].as_str(), "720p/index.m3u8");
    assert_eq!(
        observations.rendition_reads[0].rendition.as_str(),
        "720p/index.m3u8"
    );
    assert_eq!(
        observations.segment_samples[0].rendition.as_str(),
        "REDACTED/low.m3u8 (2)"
    );
    // An agent's own keys are taken as they are.
    let report = &batch().reports[0];
    let back = report.observations().unwrap();
    assert_eq!(
        back.rendition_reads[0].rendition.as_str(),
        report.polls[0].renditions[0].rendition
    );
}

#[test]
fn a_batch_counts_every_read_and_sample() {
    assert_eq!(batch().observation_count(), 5);
}

/// The first read's snapshot of the sample batch.
fn snapshot_of(report: &mut EndpointReport) -> &mut Snapshot {
    match &mut report.polls[0].renditions[0].outcome {
        ReadOutcome::Ok(snapshot) => snapshot,
        ReadOutcome::Failed(_) => panic!("the first read succeeded"),
    }
}

/// The first sample's download times and bytes.
fn download_of(
    report: &mut EndpointReport,
) -> (&mut SignedDuration, &mut SignedDuration, &mut u64) {
    match &mut report.samples[0].outcome {
        SampleOutcome::Downloaded {
            time_to_first_byte,
            total,
            bytes,
        } => (time_to_first_byte, total, bytes),
        SampleOutcome::Failed(_) => panic!("the first sample is a download"),
    }
}

/// Every number of a report the server does arithmetic with is bounded here, before any of it:
/// an offset or a duration no agent could have measured, and byte counts whose sums would
/// overflow, are refused with their place named. The bounds themselves are accepted.
#[test]
fn numbers_out_of_their_bounds_are_refused_with_the_place_named() {
    let day = SignedDuration::from_hours(24);
    let over = day + SignedDuration::from_millis(1);
    let negative = SignedDuration::from_millis(-1);
    let too_many = MAX_REQUEST_BYTES + 1;
    type Edit = Box<dyn Fn(&mut EndpointReport)>;
    let cases: Vec<(Edit, &str)> = vec![
        (
            Box::new(|r| r.clock_offset = Some(SignedDuration::MIN)),
            "clock_offset: ",
        ),
        (
            Box::new(move |r| r.clock_offset = Some(over)),
            "clock_offset: ",
        ),
        (
            Box::new(move |r| r.clock_offset = Some(-over)),
            "clock_offset: ",
        ),
        (
            Box::new(move |r| r.polls[0].renditions[0].elapsed = negative),
            "poll 1, rendition read 1: elapsed ",
        ),
        (
            Box::new(move |r| r.polls[0].renditions[0].elapsed = over),
            "poll 1, rendition read 1: elapsed ",
        ),
        (
            Box::new(|r| snapshot_of(r).target_duration = SignedDuration::MAX),
            "poll 1, rendition read 1: target_duration ",
        ),
        (
            Box::new(move |r| snapshot_of(r).cadence_spread = Some(negative)),
            "poll 1, rendition read 1: cadence_spread ",
        ),
        (
            Box::new(move |r| snapshot_of(r).longest_segment_duration = Some(over)),
            "poll 1, rendition read 1: longest_segment_duration ",
        ),
        (
            Box::new(move |r| {
                r.polls[0]
                    .ladder
                    .as_mut()
                    .unwrap()
                    .request
                    .as_mut()
                    .unwrap()
                    .bytes = too_many;
            }),
            "poll 1, ladder read: request bytes ",
        ),
        (
            Box::new(move |r| {
                r.polls[0].renditions[0].request.as_mut().unwrap().elapsed = over;
            }),
            "poll 1, rendition read 1: request elapsed ",
        ),
        (
            Box::new(move |r| *download_of(r).2 = too_many),
            "sample 1: bytes ",
        ),
        (
            Box::new(move |r| *download_of(r).1 = over),
            "sample 1: total ",
        ),
        (
            Box::new(move |r| *download_of(r).0 = negative),
            "sample 1: time_to_first_byte ",
        ),
        (
            Box::new(move |r| r.samples[1].segment_duration = negative),
            "sample 2: segment_duration ",
        ),
        (
            Box::new(move |r| {
                r.samples[0].request.as_mut().unwrap().time_to_first_byte = Some(over);
            }),
            "sample 1: request time_to_first_byte ",
        ),
    ];
    for (edit, place) in cases {
        let mut report = batch().reports[0].clone();
        edit(&mut report);
        let err = report.observations().unwrap_err().to_string();
        assert!(err.starts_with(place), "{place:?}: {err}");
    }

    let mut at_the_bounds = batch().reports[0].clone();
    at_the_bounds.clock_offset = Some(-day);
    at_the_bounds.polls[0].renditions[0].elapsed = day;
    at_the_bounds.polls[0].renditions[0]
        .request
        .as_mut()
        .unwrap()
        .bytes = MAX_REQUEST_BYTES;
    *download_of(&mut at_the_bounds).2 = MAX_REQUEST_BYTES;
    at_the_bounds.observations().unwrap();
}

/// Two reports of one endpoint in one batch share the batch id, so the second would be taken
/// for a retry of the first and dropped without a word: the batch is refused instead, naming
/// both places.
#[test]
fn a_batch_reporting_one_endpoint_twice_is_refused_naming_both_places() {
    let mut twice = batch();
    twice.check_endpoints().unwrap();
    let mut other = twice.reports[0].clone();
    other.endpoint_id = id(0xe2);
    twice.reports.push(other);
    twice.check_endpoints().unwrap();
    twice.reports.push(twice.reports[0].clone());
    let err = twice.check_endpoints().unwrap_err();
    assert_eq!(err.place, "report 3");
    assert_eq!(
        err.to_string(),
        format!(
            "report 3: endpoint {} is already reported in report 1; send one report per \
             endpoint in a batch",
            id(0xe1)
        )
    );
}

/// The address that answered is an address or nothing: a request record whose `server_ip` is
/// anything else does not read at all, so no such text reaches storage or the request log.
#[test]
fn a_request_records_server_ip_reads_only_as_an_address() {
    let mut record = serde_json::to_value(request()).unwrap();
    for (value, ip) in [
        ("192.0.2.10", "192.0.2.10"),
        ("2001:db8::10", "2001:db8::10"),
        ("::ffff:192.0.2.10", "::ffff:192.0.2.10"),
    ] {
        record["server_ip"] = serde_json::json!(value);
        let read: RequestRecord = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(read.server_ip, Some(ip.parse::<IpAddr>().unwrap()));
    }
    for (case, value) in [
        serde_json::json!("edge.cdn.example.com"),
        serde_json::json!("192.0.2.10:443"),
        serde_json::json!("fe80::1%eth0"),
        serde_json::json!(""),
        serde_json::json!("1".repeat(10_000)),
        serde_json::json!(3_221_225_994_u64),
    ]
    .into_iter()
    .enumerate()
    {
        record["server_ip"] = value;
        assert!(
            serde_json::from_value::<RequestRecord>(record.clone()).is_err(),
            "case {case}"
        );
    }
    record["server_ip"] = serde_json::Value::Null;
    let read: RequestRecord = serde_json::from_value(record).unwrap();
    assert_eq!(read.server_ip, None);
}

/// A warning's code names which check judges it, and reaches storage: only a plain lowercase
/// name is kept. Anything else (a typo, a token a broken agent put there) is dropped, and the
/// warning is judged as one without a code: by spec_breach on a rendition, by manifest_invalid
/// on the ladder.
#[test]
fn only_a_plain_warning_code_is_kept() {
    let with_code = |code: &str| SpecWarning {
        line: None,
        message: "m".to_owned(),
        code: Some(code.to_owned()),
    };
    let kept = |code: &str| {
        let mut report = batch().reports[0].clone();
        let ReadOutcome::Ok(snapshot) = &mut report.polls[0].renditions[0].outcome else {
            panic!("the first read failed");
        };
        snapshot.spec_warnings = vec![with_code(code)];
        let observations = report.observations().unwrap();
        let domain::ReadOutcome::Ok(read) = &observations.rendition_reads[0].outcome else {
            panic!("the first read failed");
        };
        read.spec_warnings[0].code.clone()
    };
    for plain in ["ladder_truncated", "segment_exceeds_target", "x", "a1_b2"] {
        assert_eq!(kept(plain).as_deref(), Some(plain));
    }
    let jwt = concat!("eyJ", "hbGciOiJIUzI1NiJ9.e30.c2ln");
    for odd in [
        "",
        "Ladder",
        "two words",
        "a-b",
        "_lead",
        "1st",
        jwt,
        &"a".repeat(65),
    ] {
        assert_eq!(kept(odd), None, "{odd:?}");
    }
}

/// The ladder's half of [`only_a_plain_warning_code_is_kept`]: a ladder read's warning whose
/// code is dropped is judged as a ladder warning without one, by manifest_invalid (degraded),
/// as an agent older than the codes sends its truncation warning, never by spec_breach. A
/// rendition's warning with the same code goes to spec_breach. Driven through a ladder read,
/// since a test of renditions alone leaves the ladder's routing unpinned.
#[test]
fn a_dropped_code_on_the_ladder_is_judged_by_manifest_invalid() {
    let warning = |code: &str| SpecWarning {
        line: Some(3),
        message: "m".to_owned(),
        code: Some(code.to_owned()),
    };
    let judged = |code: &str| {
        let mut report = batch().reports[0].clone();
        let Some(LadderOutcome::Ok { spec_warnings, .. }) = report.polls[0]
            .ladder
            .as_mut()
            .map(|read| &mut read.outcome)
        else {
            panic!("the batch's first poll has no good ladder read");
        };
        *spec_warnings = vec![warning(code)];
        let ReadOutcome::Ok(snapshot) = &mut report.polls[0].renditions[0].outcome else {
            panic!("the first read failed");
        };
        snapshot.spec_warnings = vec![warning(code)];
        let observations = report.observations().unwrap();
        let domain::LadderOutcome::Ok(ladder) = &observations.ladder_reads[0].outcome else {
            panic!("not a good ladder read");
        };
        let domain::ReadOutcome::Ok(read) = &observations.rendition_reads[0].outcome else {
            panic!("the first read failed");
        };
        let on_ladder = &ladder.spec_warnings[0];
        let on_rendition = &read.spec_warnings[0];
        (
            on_ladder.code.clone(),
            on_ladder.judged_by(domain::PlaylistKind::Ladder),
            on_rendition.judged_by(domain::PlaylistKind::Rendition),
        )
    };
    let jwt = concat!("eyJ", "hbGciOiJIUzI1NiJ9.e30.c2ln");
    for odd in [
        "",
        "Ladder",
        "Ladder_Truncated",
        "ladder-truncated",
        "two words",
        "_lead",
        "1st",
        jwt,
        &"a".repeat(65),
    ] {
        assert_eq!(
            judged(odd),
            (
                None,
                domain::CheckKind::ManifestInvalid,
                domain::CheckKind::SpecBreach
            ),
            "{odd:?}"
        );
    }
    // A plain code is kept and routes by itself on either playlist.
    assert_eq!(
        judged("duplicate_tag"),
        (
            Some("duplicate_tag".to_owned()),
            domain::CheckKind::SpecBreach,
            domain::CheckKind::SpecBreach
        )
    );
    assert_eq!(
        judged("ladder_truncated").1,
        domain::CheckKind::ManifestInvalid
    );
}
