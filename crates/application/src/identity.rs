//! Identity use cases: provisioning users and reading the current user.

use std::sync::Arc;

use serde_json::json;
use stonefly_domain::identity::{
    Actor, DisplayName, Email, NewUser, Role, Tenant, TenantId, TenantName, TenantSlug, User,
    UserId,
};

use crate::AppError;
use crate::audit::{AuditActor, AuditEntry};
use crate::ports::{Clock, IdGenerator, InsertOutcome, TenantRepository, UserRepository};

/// Ensure a user exists, creating the tenant and the user on first sight.
///
/// This is the just-in-time provisioning step every login goes through: the development
/// authenticator today, single sign-on later. An existing user keeps its stored role.
#[derive(Debug, Clone)]
pub struct ProvisionUser {
    pub tenant_slug: TenantSlug,
    pub tenant_name: TenantName,
    pub email: Email,
    pub display_name: DisplayName,
    pub role: Role,
}

pub struct IdentityService {
    tenants: Arc<dyn TenantRepository>,
    users: Arc<dyn UserRepository>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl std::fmt::Debug for IdentityService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityService").finish_non_exhaustive()
    }
}

impl IdentityService {
    pub fn new(
        tenants: Arc<dyn TenantRepository>,
        users: Arc<dyn UserRepository>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            tenants,
            users,
            clock,
            ids,
        }
    }

    pub async fn provision(&self, cmd: ProvisionUser, by: AuditActor) -> Result<Actor, AppError> {
        let tenant = self
            .ensure_tenant(&cmd.tenant_slug, &cmd.tenant_name, &by)
            .await?;
        let user = self.ensure_user(tenant.id(), &cmd, &by).await?;
        Ok(Actor::new(tenant.id(), user.id(), user.role()))
    }

    /// The authenticated user's own record. Needs no permission beyond being signed in.
    pub async fn me(&self, actor: &Actor) -> Result<User, AppError> {
        self.users
            .get(actor.tenant(), actor.user())
            .await?
            .ok_or(AppError::NotFound { entity: "user" })
    }

    async fn ensure_tenant(
        &self,
        slug: &TenantSlug,
        name: &TenantName,
        by: &AuditActor,
    ) -> Result<Tenant, AppError> {
        if let Some(tenant) = self.tenants.find_by_slug(slug).await? {
            return Ok(tenant);
        }
        let now = self.clock.now();
        let tenant = Tenant::new(
            TenantId::from_uuid(self.ids.new_id()),
            slug.clone(),
            name.clone(),
            now,
        );
        let audit = AuditEntry {
            id: self.ids.new_id(),
            tenant_id: tenant.id(),
            occurred_at: now,
            actor: by.clone(),
            action: "tenant.created",
            target_kind: "tenant",
            target_id: Some(tenant.id().as_uuid()),
            details: json!({ "slug": slug.as_str(), "name": name.as_str() }),
        };
        match self.tenants.insert(&tenant, &audit).await? {
            InsertOutcome::Inserted => Ok(tenant),
            // Another replica created it between our read and our insert.
            InsertOutcome::AlreadyExists => {
                self.tenants.find_by_slug(slug).await?.ok_or_else(|| {
                    AppError::Conflict(format!("tenant {slug} vanished during creation"))
                })
            }
        }
    }

    async fn ensure_user(
        &self,
        tenant: TenantId,
        cmd: &ProvisionUser,
        by: &AuditActor,
    ) -> Result<User, AppError> {
        if let Some(user) = self.users.find_by_email(tenant, &cmd.email).await? {
            return Ok(user);
        }
        let now = self.clock.now();
        let user = User::new(NewUser {
            id: UserId::from_uuid(self.ids.new_id()),
            tenant_id: tenant,
            email: cmd.email.clone(),
            display_name: cmd.display_name.clone(),
            role: cmd.role,
            now,
        });
        let audit = AuditEntry {
            id: self.ids.new_id(),
            tenant_id: tenant,
            occurred_at: now,
            actor: by.clone(),
            action: "user.created",
            target_kind: "user",
            target_id: Some(user.id().as_uuid()),
            details: json!({ "email": cmd.email.as_str(), "role": cmd.role.as_str() }),
        };
        match self.users.insert(&user, &audit).await? {
            InsertOutcome::Inserted => Ok(user),
            InsertOutcome::AlreadyExists => self
                .users
                .find_by_email(tenant, &cmd.email)
                .await?
                .ok_or_else(|| {
                    AppError::Conflict(format!("user {} vanished during creation", cmd.email))
                }),
        }
    }
}
