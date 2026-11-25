//! `stonefly-server agent-token create|list|revoke`: the tokens probe agents authenticate with
//! (ADR 0013). Run by an operator with shell access to the server, the way database access is
//! granted, because a token hands out the tenant's credentials to whoever holds it.

use std::io::Write;
use std::sync::Arc;

use anyhow::Context;
use secrecy::ExposeSecret;
use stonefly_application::agents::AgentTokenService;
use stonefly_application::ports::{AgentToken, TenantRepository};
use stonefly_application::system::{SystemClock, UuidV7Generator};
use stonefly_domain::agents::AgentTokenId;
use stonefly_domain::identity::{TenantId, TenantSlug};
use stonefly_infra_crypto::RandomTokenMinter;
use stonefly_infra_postgres::{PgAgentTokenRepository, PgTenantRepository, connect_lazy};

use crate::config::{AgentTokenAction, AgentTokenArgs};

pub(crate) async fn run(args: AgentTokenArgs) -> anyhow::Result<()> {
    let pool = connect_lazy(
        args.db.database_url.expose_secret(),
        &args.db.to_config("stonefly-server-agent-token"),
    )
    .context("invalid database configuration")?;
    let tokens = AgentTokenService::new(
        Arc::new(PgAgentTokenRepository::new(pool.clone())),
        Arc::new(RandomTokenMinter),
        Arc::new(SystemClock),
        Arc::new(UuidV7Generator),
    );
    let tenants = PgTenantRepository::new(pool.clone());
    // Written in one go at the end, so a failure halfway prints nothing misleading.
    let mut out = Vec::new();
    let result = execute(&args.action, &tokens, &tenants, &mut out).await;
    pool.close().await;
    result?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&out)?;
    stdout.flush()?;
    Ok(())
}

async fn tenant(tenants: &dyn TenantRepository, slug: &TenantSlug) -> anyhow::Result<TenantId> {
    Ok(tenants
        .find_by_slug(slug)
        .await
        .context("cannot read tenants")?
        .with_context(|| format!("no tenant with slug {:?}", slug.as_str()))?
        .id())
}

/// One action, its output written to `out`. The token is written once, by `create`, and
/// nowhere else: not to the log, not by `list`.
pub(crate) async fn execute(
    action: &AgentTokenAction,
    tokens: &AgentTokenService,
    tenants: &dyn TenantRepository,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    match action {
        AgentTokenAction::Create {
            tenant: slug,
            name,
            region,
        } => {
            let tenant = tenant(tenants, slug).await?;
            let created = tokens
                .create(tenant, name.clone(), region.clone())
                .await
                .context("cannot create the agent token")?;
            tracing::info!(
                token_id = %created.token.id,
                tenant = slug.as_str(),
                region = %created.token.region,
                "agent token created"
            );
            writeln!(out, "Created agent token {}", created.token.id)?;
            describe(out, &created.token, slug)?;
            writeln!(
                out,
                "\nThe token follows: sfa_ and 64 hexadecimal characters. It is shown this once \
                 and cannot be shown again: only its SHA-256 is stored. Keep it in a secret \
                 store; secret scanners recognise the sfa_ prefix if it leaks.\n"
            )?;
            writeln!(out, "{}", created.secret.expose_secret())?;
        }
        AgentTokenAction::List { tenant: slug } => {
            let tenant = tenant(tenants, slug).await?;
            let listed = tokens.list(tenant).await.context("cannot list tokens")?;
            writeln!(
                out,
                "{:<36}  {:<12}  {:<24}  {:<25}  NAME",
                "ID", "REGION", "CREATED", "REVOKED"
            )?;
            for token in listed {
                writeln!(
                    out,
                    "{:<36}  {:<12}  {:<24}  {:<25}  {}",
                    token.id.to_string(),
                    token.region.as_str(),
                    token.created_at.to_string(),
                    token
                        .revoked_at
                        .map_or_else(|| "-".to_owned(), |at| at.to_string()),
                    token.name.as_str()
                )?;
            }
        }
        AgentTokenAction::Revoke { tenant: slug, id } => {
            let tenant = tenant(tenants, slug).await?;
            let id = AgentTokenId::from_uuid(*id);
            tokens
                .revoke(tenant, id)
                .await
                .with_context(|| format!("cannot revoke agent token {id}"))?;
            tracing::info!(token_id = %id, tenant = slug.as_str(), "agent token revoked");
            writeln!(
                out,
                "Revoked agent token {id}. Agents presenting it are refused from now on."
            )?;
        }
    }
    Ok(())
}

fn describe(out: &mut impl Write, token: &AgentToken, tenant: &TenantSlug) -> anyhow::Result<()> {
    writeln!(out, "  name:   {}", token.name)?;
    writeln!(out, "  region: {}", token.region)?;
    writeln!(out, "  tenant: {}", tenant.as_str())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, reason = "tests")]

    use serde_json::json;
    use stonefly_application::audit::{AuditActor, AuditEntry};
    use stonefly_application::ports::{Clock, TokenMinter};
    use stonefly_domain::agents::{AgentName, Region, has_agent_token_form};
    use stonefly_domain::identity::{Tenant, TenantName};
    use stonefly_testkit::{FixedClock, InMemoryAgentStore, InMemoryIdentityStore, SequentialIds};
    use uuid::Uuid;

    use super::*;

    struct Harness {
        store: Arc<InMemoryAgentStore>,
        identity: InMemoryIdentityStore,
        tokens: AgentTokenService,
    }

    async fn harness() -> Harness {
        let store = Arc::new(InMemoryAgentStore::default());
        let clock = Arc::new(FixedClock::default_start());
        let identity = InMemoryIdentityStore::default();
        let tenant = Tenant::new(
            TenantId::from_uuid(Uuid::from_u128(1)),
            TenantSlug::parse("default").unwrap(),
            TenantName::parse("default").unwrap(),
            clock.now(),
        );
        identity
            .insert(
                &tenant,
                &AuditEntry {
                    id: Uuid::from_u128(99),
                    tenant_id: tenant.id(),
                    occurred_at: clock.now(),
                    actor: AuditActor::System("test"),
                    action: "tenant.created",
                    target_kind: "tenant",
                    target_id: None,
                    details: json!({}),
                },
            )
            .await
            .unwrap();
        Harness {
            tokens: AgentTokenService::new(
                store.clone(),
                Arc::new(RandomTokenMinter),
                clock,
                Arc::new(SequentialIds::default()),
            ),
            store,
            identity,
        }
    }

    fn create() -> AgentTokenAction {
        AgentTokenAction::Create {
            tenant: TenantSlug::parse("default").unwrap(),
            name: AgentName::parse("home agents").unwrap(),
            region: Region::parse("home").unwrap(),
        }
    }

    async fn run_action(h: &Harness, action: &AgentTokenAction) -> anyhow::Result<String> {
        let mut out = Vec::new();
        execute(action, &h.tokens, &h.identity, &mut out).await?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn a_token_is_printed_once_stored_hashed_and_refused_once_revoked() {
        let h = harness().await;
        let printed = run_action(&h, &create()).await.unwrap();
        let token = printed.lines().last().unwrap().to_owned();
        // `sfa_` and 64 lowercase hex characters: the form secret scanners look for.
        assert_eq!(token.len(), 68, "{printed}");
        assert!(token.starts_with("sfa_"), "{printed}");
        assert!(has_agent_token_form(&token), "{printed}");
        assert_eq!(printed.matches(&token).count(), 1);
        // The text around it names the form, so whoever stores it knows what a leak looks like.
        assert!(printed.replace(&token, "").contains("sfa_"), "{printed}");

        // Stored as the SHA-256 of the whole token, prefix included, never as itself.
        let rows = h.store.token_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, RandomTokenMinter.hash(&token));
        assert_ne!(rows[0].1, RandomTokenMinter.hash(&token[4..]));
        assert_ne!(&rows[0].1.0[..], &token.as_bytes()[..32]);
        // Nothing else shows it: not the list, not the audit trail.
        let list = run_action(
            &h,
            &AgentTokenAction::List {
                tenant: TenantSlug::parse("default").unwrap(),
            },
        )
        .await
        .unwrap();
        assert!(!list.contains(&token));
        assert!(list.contains("home agents"));
        assert!(
            h.store
                .audit_entries()
                .iter()
                .all(|entry| !entry.details.to_string().contains(&token))
        );

        let principal = h.tokens.authenticate(&token).await.unwrap();
        assert!(principal.is_some());
        let id = rows[0].0.id;
        let revoked = run_action(
            &h,
            &AgentTokenAction::Revoke {
                tenant: TenantSlug::parse("default").unwrap(),
                id: id.as_uuid(),
            },
        )
        .await
        .unwrap();
        assert!(revoked.contains(&id.to_string()));
        assert_eq!(h.tokens.authenticate(&token).await.unwrap(), None);
        let list = run_action(
            &h,
            &AgentTokenAction::List {
                tenant: TenantSlug::parse("default").unwrap(),
            },
        )
        .await
        .unwrap();
        let row = list.lines().nth(1).unwrap();
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            [
                id.to_string().as_str(),
                "home",
                "2027-01-15T08:00:00Z",
                "2027-01-15T08:00:00Z",
                "home",
                "agents"
            ],
            "{list}"
        );
    }

    #[tokio::test]
    async fn an_unknown_tenant_or_token_is_an_error_and_prints_nothing() {
        let h = harness().await;
        let action = AgentTokenAction::Create {
            tenant: TenantSlug::parse("nobody").unwrap(),
            name: AgentName::parse("x").unwrap(),
            region: Region::parse("home").unwrap(),
        };
        let mut out = Vec::new();
        let err = execute(&action, &h.tokens, &h.identity, &mut out)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("nobody"));
        assert!(out.is_empty());
        let err = run_action(
            &h,
            &AgentTokenAction::Revoke {
                tenant: TenantSlug::parse("default").unwrap(),
                id: Uuid::from_u128(5),
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("not found"), "{err:#}");
    }
}
