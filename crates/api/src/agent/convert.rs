//! Between the protocol's messages and the application's types.

use secrecy::SecretString;
use stonefly_application::agents::{AgentAssignment, ProbeTestJobView};
use stonefly_application::ports::{LadderInput, PollInput, ReadInput, ReportInput, SampleInput};
use stonefly_domain::monitoring::{AllowedHosts, Credential, EndpointId, EndpointSource};
use stonefly_protocol as protocol;
use stonefly_protocol::SecretValue;

/// The assignment as the agent receives it, credential included.
pub(super) fn assignment(assignment: &AgentAssignment) -> protocol::Assignment {
    let endpoint = &assignment.endpoint;
    protocol::Assignment {
        endpoint_id: endpoint.id().as_uuid(),
        channel_id: endpoint.channel_id().as_uuid(),
        generation: assignment.generation,
        config_version: assignment.config_version.clone(),
        format: endpoint.format().as_str().to_owned(),
        source: source(endpoint.source()),
        credential: assignment.credential.as_ref().map(credential),
        allowed_hosts: hosts(assignment.allowed_hosts.as_ref()),
        probe: protocol::ProbeSettings::from(&assignment.probe),
    }
}

pub(super) fn probe_test(job: &ProbeTestJobView) -> protocol::ProbeTestJob {
    protocol::ProbeTestJob {
        id: job.test.id,
        format: job.test.format.as_str().to_owned(),
        source: source(&job.test.source),
        credential: job.credential.as_ref().map(credential),
        allowed_hosts: hosts(job.allowed_hosts.as_ref()),
        deadline: job.test.expires_at,
    }
}

fn source(source: &EndpointSource) -> protocol::Source {
    match source {
        EndpointSource::Static { url } => protocol::Source::Static {
            url: url.as_str().to_owned(),
        },
    }
}

fn hosts(hosts: Option<&AllowedHosts>) -> Vec<String> {
    hosts.map(AllowedHosts::to_strings).unwrap_or_default()
}

fn secret(value: &SecretString) -> SecretValue {
    SecretValue::new(value.clone())
}

fn pairs<'a>(
    pairs: impl Iterator<Item = (&'a str, &'a SecretString)>,
) -> Vec<(String, SecretValue)> {
    pairs
        .map(|(name, value)| (name.to_owned(), secret(value)))
        .collect()
}

fn credential(credential: &Credential) -> protocol::Credential {
    match credential {
        Credential::Static(fixed) => protocol::Credential::Static {
            headers: pairs(fixed.headers()),
            query_parameters: pairs(fixed.query_parameters()),
            cookies: pairs(fixed.cookies()),
            bearer_token: fixed.bearer_token().map(secret),
        },
    }
}

/// A report as the application ingests it: the domain's observations to judge, each with the
/// read as the agent sent it to store. `Err` names the place of the first value that breaks a
/// domain rule.
pub(super) fn report(report: &protocol::EndpointReport) -> Result<ReportInput, String> {
    let observations = report.observations().map_err(|err| err.to_string())?;
    let mut ladders = observations.ladder_reads.into_iter();
    let mut reads = observations.rendition_reads.into_iter();
    let mut polls = Vec::with_capacity(report.polls.len());
    for poll in &report.polls {
        let ladder = match &poll.ladder {
            Some(sent) => Some(LadderInput {
                read: ladders.next().ok_or_else(misaligned)?,
                stored: stored(sent)?,
                bytes: sent.request.as_ref().map_or(0, |request| request.bytes),
            }),
            None => None,
        };
        let mut renditions = Vec::with_capacity(poll.renditions.len());
        for sent in &poll.renditions {
            renditions.push(ReadInput {
                read: reads.next().ok_or_else(misaligned)?,
                stored: stored(sent)?,
                bytes: sent.request.as_ref().map_or(0, |request| request.bytes),
            });
        }
        polls.push(PollInput { ladder, renditions });
    }
    let samples = report
        .samples
        .iter()
        .zip(observations.segment_samples)
        .map(|(sent, sample)| {
            Ok(SampleInput {
                sample,
                request: sent.request.as_ref().map(stored).transpose()?,
                bytes: sent.request.as_ref().map_or(0, |request| request.bytes),
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(ReportInput {
        endpoint_id: EndpointId::from_uuid(report.endpoint_id),
        generation: report.generation,
        clock_offset: report.clock_offset,
        polls,
        samples,
    })
}

fn stored(value: &impl serde::Serialize) -> Result<serde_json::Value, String> {
    serde_json::to_value(value).map_err(|err| err.to_string())
}

/// `observations()` converts every read in order, so this cannot happen; refused rather than
/// stored out of place if it ever does.
fn misaligned() -> String {
    "the report's reads could not be matched to its polls".to_owned()
}
