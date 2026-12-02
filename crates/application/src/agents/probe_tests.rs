//! Probe tests as the public API sees them: an operator asks for one, an agent runs it, the
//! console reads the result.

use std::sync::Arc;

use jiff::SignedDuration;
use serde_json::json;
use stonefly_domain::ValidationError;
use stonefly_domain::identity::{Actor, Permission};
use stonefly_domain::monitoring::{AuthProfileId, EndpointSource, StreamFormat};
use uuid::Uuid;

use crate::AppError;
use crate::audit::{AuditActor, AuditEntry};
use crate::monitoring::RecordScrubber;
use crate::ports::{
    Clock, IdGenerator, ProbeTest, ProbeTestRepository, ProbeTestStatus, Reference, WriteOutcome,
};

/// What to test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProbeTest {
    pub format: StreamFormat,
    pub source: EndpointSource,
    pub auth_profile_id: Option<AuthProfileId>,
}

pub struct ProbeTestService {
    tests: Arc<dyn ProbeTestRepository>,
    /// Scrubs the auth profile's secret values from what the agent reported.
    scrubber: Arc<RecordScrubber>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    /// How long a test may wait for an agent and run before it expires.
    ttl: SignedDuration,
}

impl std::fmt::Debug for ProbeTestService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeTestService")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl ProbeTestService {
    /// Thirty seconds: an agent picks a test up within a second of its next poll check, and a
    /// test's fetches are bounded by the fetcher's own limits well inside that.
    pub const DEFAULT_TTL: SignedDuration = SignedDuration::from_secs(30);

    /// The most tests a tenant may have waiting for an agent or running at once. An operator
    /// tests one stream at a time and a test is over within seconds (30 at most), so ten
    /// leaves room for several operators onboarding streams together, while a flood of
    /// requests, or using the agents to fetch arbitrary URLs, is held to ten fetches in
    /// flight per tenant, about one every three seconds sustained.
    pub const MAX_OPEN_PER_TENANT: u32 = 10;

    pub fn new(
        tests: Arc<dyn ProbeTestRepository>,
        scrubber: Arc<RecordScrubber>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        ttl: SignedDuration,
    ) -> Self {
        Self {
            tests,
            scrubber,
            clock,
            ids,
            ttl,
        }
    }

    /// Queues a test for the agents. The URL's host must be one of the auth profile's allowed
    /// hosts, as for an endpoint, or the test would send the credential where it may not go;
    /// and the tenant may have at most [`Self::MAX_OPEN_PER_TENANT`] tests open.
    pub async fn create(&self, actor: &Actor, spec: NewProbeTest) -> Result<ProbeTest, AppError> {
        actor.require(Permission::ProbeTestsRun)?;
        let now = self.clock.now();
        let test = ProbeTest {
            id: self.ids.new_id(),
            tenant_id: actor.tenant(),
            requested_by: Some(actor.user()),
            format: spec.format,
            source: spec.source,
            auth_profile_id: spec.auth_profile_id,
            status: ProbeTestStatus::Pending,
            agent_id: None,
            result: None,
            created_at: now,
            claimed_at: None,
            completed_at: None,
            expires_at: now.checked_add(self.ttl).unwrap_or(now),
        };
        let audit = AuditEntry {
            id: self.ids.new_id(),
            tenant_id: actor.tenant(),
            occurred_at: now,
            actor: AuditActor::from(actor),
            action: "probe_test.requested",
            target_kind: "probe_test",
            target_id: Some(test.id),
            // The host only: a playback URL carries its token in the path or query.
            details: json!({
                "format": test.format.as_str(),
                "source": { "kind": test.source.kind().as_str(), "host": test.source.host() },
                "auth_profile_id": test.auth_profile_id.map(|id| id.as_uuid()),
            }),
        };
        match self
            .tests
            .insert(&test, &audit, Self::MAX_OPEN_PER_TENANT)
            .await?
        {
            WriteOutcome::Written => Ok(test),
            WriteOutcome::LimitReached { limit } => Err(AppError::TooManyProbeTests { limit }),
            WriteOutcome::MissingReference(Reference::AuthProfile) => {
                Err(ValidationError::new("auth_profile_id", "no such auth profile").into())
            }
            WriteOutcome::HostNotAllowed { .. } => Err(ValidationError::new(
                "source.url",
                "the URL's host is not one of the auth profile's allowed_hosts, so its \
                 credential would be sent where it is not meant to go",
            )
            .into()),
            other @ (WriteOutcome::NotFound
            | WriteOutcome::VersionConflict { .. }
            | WriteOutcome::NameTaken
            | WriteOutcome::EndpointNameTaken { .. }
            | WriteOutcome::MissingReference(
                Reference::Channel | Reference::ProbeProfile | Reference::Schedule,
            )
            | WriteOutcome::HostsInUse { .. }
            | WriteOutcome::InUse { .. }) => {
                Err(AppError::Conflict(format!("unexpected outcome {other:?}")))
            }
        }
    }

    /// A test and what its agent reported, with the auth profile's secret values scrubbed.
    ///
    /// Only to the user who asked for it, or an administrator: a test holds a URL nobody saved,
    /// often with its token, and other operators of the tenant have no need of it. Anyone else
    /// is told there is no such test, as for another tenant's.
    pub async fn get(&self, actor: &Actor, id: Uuid) -> Result<ProbeTest, AppError> {
        actor.require(Permission::ProbeTestsRun)?;
        let mut test = self
            .tests
            .get(actor.tenant(), id)
            .await?
            .filter(|test| {
                test.requested_by == Some(actor.user()) || actor.can(Permission::Administer)
            })
            .ok_or(AppError::NotFound {
                entity: "probe test",
            })?;
        if let Some(result) = &mut test.result {
            self.scrubber
                .redactor(test.tenant_id, test.auth_profile_id)
                .await?
                .scrub(result);
        }
        Ok(test)
    }
}
