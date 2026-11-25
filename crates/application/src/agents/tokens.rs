//! Agent tokens: created, listed and revoked by an operator with shell access to the server
//! (`stonefly-server agent-token`), and resolved on every agent request.

use std::sync::Arc;

use jiff::Timestamp;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use stonefly_domain::agents::{AgentName, AgentTokenId, Region};
use stonefly_domain::identity::TenantId;

use super::AgentPrincipal;
use crate::AppError;
use crate::audit::{AuditActor, AuditEntry};
use crate::ports::{
    AgentToken, AgentTokenRepository, Clock, IdGenerator, RepoError, TokenMinter, WriteOutcome,
};

/// The audit actor of every token change: the command run on the server.
const ACTOR: &str = "agent-token";

/// A token just created: its record, and the token itself, which exists nowhere else and is
/// shown to the operator once.
#[derive(Debug)]
pub struct CreatedToken {
    pub token: AgentToken,
    pub secret: SecretString,
}

pub struct AgentTokenService {
    tokens: Arc<dyn AgentTokenRepository>,
    minter: Arc<dyn TokenMinter>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for AgentTokenService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentTokenService").finish_non_exhaustive()
    }
}

impl AgentTokenService {
    pub fn new(
        tokens: Arc<dyn AgentTokenRepository>,
        minter: Arc<dyn TokenMinter>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            tokens,
            minter,
            clock,
            ids,
        }
    }

    /// Mints a token, stores only its hash, and returns it once.
    pub async fn create(
        &self,
        tenant: TenantId,
        name: AgentName,
        region: Region,
    ) -> Result<CreatedToken, AppError> {
        let now = self.clock.now();
        let secret = self
            .minter
            .mint()
            .map_err(|err| AppError::Internal(RepoError::Other(Box::new(err))))?;
        let hash = self.minter.hash(secret.expose_secret());
        let token = AgentToken {
            id: AgentTokenId::from_uuid(self.ids.new_id()),
            tenant_id: tenant,
            name,
            region,
            created_at: now,
            revoked_at: None,
        };
        let audit = self.audit(&token, "agent_token.created", now);
        match self.tokens.insert(&token, &hash, &audit).await? {
            WriteOutcome::Written => Ok(CreatedToken { token, secret }),
            WriteOutcome::NameTaken => Err(AppError::Conflict(format!(
                "a live agent token named {:?} already exists",
                token.name.as_str()
            ))),
            other @ (WriteOutcome::NotFound
            | WriteOutcome::VersionConflict { .. }
            | WriteOutcome::EndpointNameTaken { .. }
            | WriteOutcome::MissingReference(_)
            | WriteOutcome::HostNotAllowed { .. }
            | WriteOutcome::HostsInUse { .. }
            | WriteOutcome::InUse { .. }
            | WriteOutcome::LimitReached { .. }) => Err(unexpected(other)),
        }
    }

    pub async fn list(&self, tenant: TenantId) -> Result<Vec<AgentToken>, AppError> {
        Ok(self.tokens.list(tenant).await?)
    }

    /// Revokes a live token. Agents presenting it are refused from their next request on.
    pub async fn revoke(&self, tenant: TenantId, id: AgentTokenId) -> Result<(), AppError> {
        let now = self.clock.now();
        let audit = AuditEntry {
            id: self.ids.new_id(),
            tenant_id: tenant,
            occurred_at: now,
            actor: AuditActor::System(ACTOR),
            action: "agent_token.revoked",
            target_kind: "agent_token",
            target_id: Some(id.as_uuid()),
            details: json!({}),
        };
        match self.tokens.revoke(tenant, id, now, &audit).await? {
            WriteOutcome::Written => Ok(()),
            WriteOutcome::NotFound => Err(AppError::NotFound {
                entity: "live agent token",
            }),
            other @ (WriteOutcome::VersionConflict { .. }
            | WriteOutcome::NameTaken
            | WriteOutcome::EndpointNameTaken { .. }
            | WriteOutcome::MissingReference(_)
            | WriteOutcome::HostNotAllowed { .. }
            | WriteOutcome::HostsInUse { .. }
            | WriteOutcome::InUse { .. }
            | WriteOutcome::LimitReached { .. }) => Err(unexpected(other)),
        }
    }

    /// The principal behind a presented token, `None` for a token that is unknown or revoked.
    pub async fn authenticate(&self, token: &str) -> Result<Option<AgentPrincipal>, AppError> {
        let hash = self.minter.hash(token);
        Ok(self
            .tokens
            .find_live(&hash)
            .await?
            .map(|token| AgentPrincipal {
                token_id: token.id,
                tenant: token.tenant_id,
                region: token.region,
            }))
    }

    fn audit(&self, token: &AgentToken, action: &'static str, at: Timestamp) -> AuditEntry {
        AuditEntry {
            id: self.ids.new_id(),
            tenant_id: token.tenant_id,
            occurred_at: at,
            actor: AuditActor::System(ACTOR),
            action,
            target_kind: "agent_token",
            target_id: Some(token.id.as_uuid()),
            // Never the token or its hash.
            details: json!({ "name": token.name.as_str(), "region": token.region.as_str() }),
        }
    }
}

fn unexpected(outcome: WriteOutcome) -> AppError {
    AppError::Conflict(format!("unexpected outcome {outcome:?}"))
}
