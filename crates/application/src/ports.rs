//! Ports: the traits the use cases need from the outside world.
//!
//! Each port is object safe (`Arc<dyn Port>`) so the composition root can choose the adapter
//! at runtime and tests can use the fakes in `stonefly-testkit`.

use async_trait::async_trait;
use jiff::Timestamp;
use stonefly_domain::identity::{Email, Tenant, TenantId, TenantSlug, User, UserId};
use uuid::Uuid;

use crate::audit::AuditEntry;

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A storage failure, classified by what the caller can do about it.
#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    /// The store cannot be reached or timed out. Retrying may succeed.
    #[error("storage unavailable")]
    Unavailable(#[source] BoxError),

    /// A uniqueness or version check failed.
    #[error("conflict: {0}")]
    Conflict(String),

    /// Stored data no longer satisfies the domain rules.
    #[error("stored data is invalid")]
    Corrupt(#[source] BoxError),

    #[error("storage error")]
    Other(#[source] BoxError),
}

/// Whether an insert created the row or found it already present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    Inserted,
    AlreadyExists,
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

pub trait IdGenerator: Send + Sync {
    fn new_id(&self) -> Uuid;
}

#[async_trait]
pub trait TenantRepository: Send + Sync {
    async fn find_by_slug(&self, slug: &TenantSlug) -> Result<Option<Tenant>, RepoError>;

    /// Stores the tenant and its audit entry atomically. A tenant with the same slug already
    /// present is not an error: the outcome says so and nothing is written.
    async fn insert(&self, tenant: &Tenant, audit: &AuditEntry)
    -> Result<InsertOutcome, RepoError>;
}

#[async_trait]
pub trait UserRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: UserId) -> Result<Option<User>, RepoError>;

    async fn find_by_email(
        &self,
        tenant: TenantId,
        email: &Email,
    ) -> Result<Option<User>, RepoError>;

    /// Stores the user and its audit entry atomically. A user with the same email in the
    /// tenant already present is not an error: the outcome says so and nothing is written.
    async fn insert(&self, user: &User, audit: &AuditEntry) -> Result<InsertOutcome, RepoError>;
}

/// A dependency the service needs in order to serve traffic. Readiness reports each one.
#[async_trait]
pub trait DependencyCheck: Send + Sync {
    fn name(&self) -> &'static str;

    async fn check(&self) -> Result<(), RepoError>;
}
