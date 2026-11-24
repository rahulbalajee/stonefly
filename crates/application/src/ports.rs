//! Ports: the traits the use cases need from the outside world.
//!
//! Each port is object safe (`Arc<dyn Port>`) so the composition root can choose the adapter
//! at runtime and tests can use the fakes in `stonefly-testkit`.

use std::fmt;

use async_trait::async_trait;
use jiff::Timestamp;
use secrecy::SecretSlice;
use stonefly_domain::identity::{Email, Tenant, TenantId, TenantSlug, User, UserId};
use stonefly_domain::monitoring::AuthProfileId;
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

// --- secrets ----------------------------------------------------------------------------------

/// What a secret is for. Part of its [`SecretContext`], so a ciphertext sealed for one purpose
/// never opens as another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPurpose {
    /// The credential of an auth profile.
    AuthProfileCredential,
}

impl SecretPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthProfileCredential => "auth_profile_credential",
        }
    }
}

/// Which secret a ciphertext belongs to: its purpose, its tenant and the row that owns it.
///
/// Every adapter binds the whole context into the ciphertext (as AEAD associated data, or as a
/// KMS encryption context later). A sealed value copied to another auth profile or another
/// tenant, by a bug or by someone with write access to the database, then fails to open
/// instead of quietly handing one stream's credential to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretContext {
    purpose: SecretPurpose,
    tenant: TenantId,
    owner: Uuid,
}

impl SecretContext {
    pub fn auth_profile(tenant: TenantId, profile: AuthProfileId) -> Self {
        Self {
            purpose: SecretPurpose::AuthProfileCredential,
            tenant,
            owner: profile.as_uuid(),
        }
    }

    pub fn purpose(&self) -> SecretPurpose {
        self.purpose
    }

    pub fn tenant(&self) -> TenantId {
        self.tenant
    }

    pub fn owner(&self) -> Uuid {
        self.owner
    }

    /// The context as associated data: `stonefly/v1/`, the purpose name, a zero byte, then the
    /// tenant id and the owner id as 16 bytes each. Fixed layout, so the same context always
    /// gives the same bytes and no two contexts share them.
    pub fn associated_data(&self) -> Vec<u8> {
        let purpose = self.purpose.as_str().as_bytes();
        let mut data = Vec::with_capacity(12 + purpose.len() + 1 + 32);
        data.extend_from_slice(b"stonefly/v1/");
        data.extend_from_slice(purpose);
        data.push(0);
        data.extend_from_slice(self.tenant.as_uuid().as_bytes());
        data.extend_from_slice(self.owner.as_bytes());
        data
    }
}

/// A secret as stored: the id of the key that sealed it, and the adapter's ciphertext (which
/// carries its own nonce and authentication tag). The key id says which key, and so which key
/// source, can open it, which is what makes rotation and a later KMS adapter additive.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedSecret {
    pub key_id: String,
    pub ciphertext: Vec<u8>,
}

impl fmt::Debug for SealedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedSecret")
            .field("key_id", &self.key_id)
            .field("ciphertext_len", &self.ciphertext.len())
            .finish()
    }
}

/// Why a secret could not be sealed or opened. No variant carries plaintext.
#[derive(Debug, thiserror::Error)]
pub enum CipherError {
    /// This process has no key to seal with (local development started without a key file).
    #[error("secret encryption is not configured")]
    NotConfigured,

    /// The sealed value names a key this process does not hold.
    #[error("no key with id {0} is loaded")]
    UnknownKey(String),

    /// Authentication failed: another key with the same id, another context, or tampering.
    #[error("the sealed secret could not be opened")]
    Open,

    /// The ciphertext is not in a layout this adapter writes.
    #[error("the sealed secret is malformed: {0}")]
    Malformed(&'static str),

    /// Encryption itself failed (the system random number generator, or an oversize input).
    #[error("the secret could not be sealed")]
    Seal,

    /// The key source cannot be reached right now (a KMS outage, later). Retrying may succeed.
    #[error("the key source is unavailable")]
    Unavailable(#[source] BoxError),
}

/// Seals and opens small secrets, such as auth profile credentials, bound to their context.
///
/// Async because the key source may be remote: the local key file adapter answers at once, a
/// KMS envelope adapter (Phase 3) unwraps data keys over the network.
#[async_trait]
pub trait Cipher: Send + Sync {
    async fn seal(
        &self,
        plaintext: &[u8],
        context: &SecretContext,
    ) -> Result<SealedSecret, CipherError>;

    async fn open(
        &self,
        sealed: &SealedSecret,
        context: &SecretContext,
    ) -> Result<SecretSlice<u8>, CipherError>;
}
