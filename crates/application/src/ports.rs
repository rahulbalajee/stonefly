//! Ports: the traits the use cases need from the outside world.
//!
//! Each port is object safe (`Arc<dyn Port>`) so the composition root can choose the adapter
//! at runtime and tests can use the fakes in `stonefly-testkit`.

use std::fmt;

use async_trait::async_trait;
use jiff::Timestamp;
use secrecy::SecretSlice;
use stonefly_domain::identity::{Email, Tenant, TenantId, TenantSlug, User, UserId};
use stonefly_domain::monitoring::{
    AuthProfile, AuthProfileId, Channel, ChannelId, Endpoint, EndpointId, LabelSelector,
    NamedProbeProfile, ProbeProfileId, ProbingChange,
};
use url::Url;
use uuid::Uuid;

use crate::audit::AuditEntry;

mod agents;
mod alerting;
mod status;

pub use agents::*;
pub use alerting::*;
pub use status::*;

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

// --- monitoring configuration -----------------------------------------------------------------

/// Which page of a list to read. Lists are in id order (keyset paging on the id), and ids are
/// UUIDv7, so that is roughly creation order. A cursor never repeats an item, but it can skip
/// one: an id is taken before its transaction commits, so a row that commits late with an id
/// below a cursor already handed out is not on any later page of that walk. It shows up in the
/// next walk from the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRequest {
    /// Start after this id; `None` for the first page.
    pub after: Option<Uuid>,
    /// At most this many items. The caller bounds it.
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// The id to continue after when more items follow; `None` on the last page.
    pub next_after: Option<Uuid>,
}

/// A row another one refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reference {
    Channel,
    AuthProfile,
    ProbeProfile,
}

/// What a guarded write did. Refusals the caller expects are values, not errors, so the service
/// decides what each one means for its caller; nothing is written when the outcome is not
/// `Written`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    /// No live row with this id in the tenant.
    NotFound,
    /// The row changed since the caller read it.
    VersionConflict {
        current: i64,
    },
    /// Another live row already has this name: in the tenant for channels and auth profiles,
    /// in the channel for endpoints. Names compare as the store's `lower()` folds them; the
    /// store's unique index is the only judge, never a comparison in Rust.
    NameTaken,
    /// Creating a channel with its first endpoints: this endpoint's name clashes with an
    /// earlier one of the same request.
    EndpointNameTaken {
        endpoint: EndpointId,
    },
    /// The row refers to one that does not exist, belongs to another tenant, or was deleted.
    MissingReference(Reference),
    /// This endpoint's URL host is not among its auth profile's allowed hosts, so the profile's
    /// credential would be sent somewhere it is not meant for.
    HostNotAllowed {
        endpoint: EndpointId,
    },
    /// The auth profile's new allowed hosts leave out the host of this many live endpoints
    /// that use it.
    HostsInUse {
        endpoints: i64,
    },
    /// The row is still used by this many live endpoints and cannot be deleted.
    InUse {
        endpoints: i64,
    },
    /// The tenant already has as many of these open as it may: probe tests pending or
    /// running, `limit` of them.
    LimitReached {
        limit: u32,
    },
}

/// Which endpoints a list returns. Every part given must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointFilter {
    pub channel: Option<ChannelId>,
    /// The endpoints that use this auth profile: the ones to point elsewhere before the profile
    /// can be deleted or its allowed hosts narrowed.
    pub auth_profile: Option<AuthProfileId>,
    pub labels: LabelSelector,
}

/// Channels. Every write stores its audit entries in the same transaction. Deletes are soft:
/// the row stays, so history that names it keeps its target, but it no longer appears or
/// counts for name uniqueness.
#[async_trait]
pub trait ChannelRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: ChannelId) -> Result<Option<Channel>, RepoError>;

    async fn list(
        &self,
        tenant: TenantId,
        labels: &LabelSelector,
        page: PageRequest,
    ) -> Result<Page<Channel>, RepoError>;

    /// Stores a new channel with its first endpoints, all or nothing. `NameTaken` or
    /// `MissingReference` (an endpoint's auth or probe profile) refuse the whole write.
    async fn insert(
        &self,
        channel: &Channel,
        endpoints: &[Endpoint],
        audit: &[AuditEntry],
    ) -> Result<WriteOutcome, RepoError>;

    /// Stores `channel`, whose version the caller already advanced, if the stored version is
    /// still `expected_version`.
    async fn update(
        &self,
        channel: &Channel,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// Deletes the channel and its live endpoints if the stored version is `expected_version`.
    /// `audit` records the channel; `endpoint_audit` is called once for each endpoint the delete
    /// takes with it, as the store found it, and every entry is written in the same
    /// transaction: an endpoint never disappears without its own record.
    async fn delete(
        &self,
        tenant: TenantId,
        id: ChannelId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
        endpoint_audit: EndpointAudit<'_>,
    ) -> Result<WriteOutcome, RepoError>;
}

/// Builds the audit entry for one endpoint a channel delete takes with it.
pub type EndpointAudit<'a> = &'a (dyn Fn(&Endpoint) -> AuditEntry + Send + Sync);

/// An endpoint update that may start the endpoint's probing afresh
/// ([`EndpointRepository::update`]). `change` is what the update changes of the endpoint's
/// probing; the repository starts it afresh when that probes differently
/// ([`ProbingChange::probes_differently`]), which for another probe profile turns on the kinds
/// of the two profiles, which the store holds. `ids` mints the id of the status change to
/// unknown, inside the update's transaction, so the change commits within the bound of a
/// status change's transaction after its id (ADR 0015).
#[derive(Clone, Copy)]
pub struct ProbeRestart<'a> {
    pub change: ProbingChange,
    pub ids: &'a dyn IdGenerator,
}

impl fmt::Debug for ProbeRestart<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbeRestart")
            .field("change", &self.change)
            .finish_non_exhaustive()
    }
}

/// What an endpoint update did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointUpdate {
    pub outcome: WriteOutcome,
    /// The endpoint's stored probe memory, set aside because the update changed how it is
    /// probed (cause [`MemoryResetCause::ConfigChanged`]); `None` without a restart or before
    /// the endpoint's first report. For the transport to log and count.
    pub memory_reset: Option<MemoryReset>,
}

impl EndpointUpdate {
    /// An outcome that set nothing aside.
    pub fn plain(outcome: WriteOutcome) -> Self {
        Self {
            outcome,
            memory_reset: None,
        }
    }
}

/// Endpoints, with the same transaction, version and soft-delete rules as channels. A write
/// that names a channel or an auth profile holds it for the length of the transaction, so a
/// concurrent delete of either cannot leave the endpoint pointing at a deleted row. A write
/// with an auth profile checks the URL host against the profile's allowed hosts as read under
/// that hold, so a concurrent change of the hosts cannot slip between check and write
/// (`HostNotAllowed`).
#[async_trait]
pub trait EndpointRepository: Send + Sync {
    async fn get(&self, tenant: TenantId, id: EndpointId) -> Result<Option<Endpoint>, RepoError>;

    async fn list(
        &self,
        tenant: TenantId,
        filter: &EndpointFilter,
        page: PageRequest,
    ) -> Result<Page<Endpoint>, RepoError>;

    async fn insert(
        &self,
        endpoint: &Endpoint,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// Stores `endpoint`, whose version the caller already advanced, if the stored version is
    /// still `expected_version`. With `restart` (the update changes how the endpoint may be
    /// probed, [`Endpoint::probing_change`]) the same transaction starts its probing afresh
    /// when it probes differently (ADR 0015): always for another source or format, and for
    /// another probe profile when its kind differs from the stored one's, as both are read
    /// under the row lock. Then the assignment's generation moves on, so reports of sessions
    /// running the old configuration are fenced, and the endpoint's stored probe memory is set
    /// aside, the endpoint turning unknown with a recorded status change. Otherwise, a move
    /// between profiles of one kind included, the assignment and the memory stay as they are,
    /// and the next report is judged by the new profile's severities.
    async fn update(
        &self,
        endpoint: &Endpoint,
        expected_version: i64,
        audit: &AuditEntry,
        restart: Option<ProbeRestart<'_>>,
    ) -> Result<EndpointUpdate, RepoError>;

    /// Deletes the endpoint. When that moves its channel's status (the endpoint was the
    /// reason for it), the channel change is recorded and announced as `change_id`, a UUIDv7
    /// taken like a status change's (ADR 0017).
    async fn delete(
        &self,
        tenant: TenantId,
        id: EndpointId,
        expected_version: i64,
        at: Timestamp,
        change_id: Uuid,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;
}

/// Auth profiles and their sealed credentials. Reads return the profile without its secret;
/// only [`AuthProfileRepository::sealed_credential`] hands out the ciphertext.
#[async_trait]
pub trait AuthProfileRepository: Send + Sync {
    async fn get(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<AuthProfile>, RepoError>;

    async fn list(
        &self,
        tenant: TenantId,
        page: PageRequest,
    ) -> Result<Page<AuthProfile>, RepoError>;

    /// Stores the profile with its credential, sealed for the profile's credential generation.
    async fn insert(
        &self,
        profile: &AuthProfile,
        credential: &SealedSecret,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// `credential: None` keeps the stored ciphertext and its generation; `Some` replaces both,
    /// the generation being the profile's [`AuthProfile::credential_generation`]. Refused with
    /// `HostsInUse` when the profile's allowed hosts would leave out a live endpoint using it.
    async fn update(
        &self,
        profile: &AuthProfile,
        credential: Option<&SealedSecret>,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// Refused with `InUse` while a live endpoint refers to the profile. A deleted profile's
    /// ciphertext is erased, not kept behind a flag.
    async fn delete(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    async fn sealed_credential(
        &self,
        tenant: TenantId,
        id: AuthProfileId,
    ) -> Result<Option<StoredSecret>, RepoError>;
}

/// How a probe agent's fetcher shows a URL in the records it sends (ADR 0016): the rules that
/// put `REDACTED` where a URL may carry a secret. The server holds them to fill a recorded URL
/// back from its endpoint's URL ([`crate::monitoring::fill_url`]), which accepts a fill only
/// when these rules turn it back into the URL shown, so one they would show otherwise is refused.
pub trait UrlRedaction: Send + Sync {
    /// `url` as a record shows it.
    fn redact(&self, url: &Url) -> String;
}

/// The probe profiles a tenant can choose from: the built-ins, which every tenant shares and
/// nobody changes, and the tenant's own live profiles. Writes concern a tenant's own profiles
/// only, scoped by tenant in every statement, so a built-in is never found to change.
#[async_trait]
pub trait ProbeProfileRepository: Send + Sync {
    /// The built-ins first, lightest first, then the tenant's live profiles in id order, a
    /// page at a time. Nothing makes a tenant's id sort after the built-ins' fixed ones, so
    /// the order is not the ids' alone: a cursor on a built-in continues with the built-ins
    /// after it and then the tenant's own, and any other cursor with the tenant's own after it.
    async fn list(
        &self,
        tenant: TenantId,
        page: PageRequest,
    ) -> Result<Page<NamedProbeProfile>, RepoError>;

    /// A built-in, or a live profile of the tenant.
    async fn get(
        &self,
        tenant: TenantId,
        id: ProbeProfileId,
    ) -> Result<Option<NamedProbeProfile>, RepoError>;

    /// Stores a tenant's new profile, created `at`. `NameTaken` when a live profile of the
    /// tenant or a built-in has the name, as the store's `lower()` folds it.
    async fn insert(
        &self,
        profile: &NamedProbeProfile,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// Stores `profile`'s name, description and check severities, whose version the caller
    /// already advanced, if the stored version is still `expected_version`. The severities are
    /// written only when they differ from what the stored ones read as, and then keep every
    /// stored entry of a kind this build does not know, so a rename never rewrites them and a
    /// newer build's overrides survive. Never its kind, which is fixed, so the update changes
    /// how its endpoints are judged and nothing else: no assignment's generation moves and no
    /// endpoint's measurements are set aside. Their next report is judged by the new
    /// severities.
    async fn update(
        &self,
        profile: &NamedProbeProfile,
        expected_version: i64,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;

    /// Refused with `InUse` while a live endpoint uses the profile. An endpoint write naming
    /// the profile holds it until it commits, so the two never pass each other.
    async fn delete(
        &self,
        tenant: TenantId,
        id: ProbeProfileId,
        expected_version: i64,
        at: Timestamp,
        audit: &AuditEntry,
    ) -> Result<WriteOutcome, RepoError>;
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

/// Which secret a ciphertext belongs to: its purpose, its tenant, the row that owns it and the
/// generation of the value (the owner's version when it was sealed).
///
/// Every adapter binds the whole context into the ciphertext (as AEAD associated data, or as a
/// KMS encryption context later). A sealed value copied to another auth profile or another
/// tenant, by a bug or by someone with write access to the database, then fails to open
/// instead of quietly handing one stream's credential to another. The generation does the same
/// across time: a replaced (revoked) credential's ciphertext copied back over the current one
/// does not open, unless its stored generation is rolled back with it (ADR 0014 says why that
/// residue remains).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretContext {
    purpose: SecretPurpose,
    tenant: TenantId,
    owner: Uuid,
    generation: i64,
}

impl SecretContext {
    pub fn auth_profile(tenant: TenantId, profile: AuthProfileId, generation: i64) -> Self {
        Self {
            purpose: SecretPurpose::AuthProfileCredential,
            tenant,
            owner: profile.as_uuid(),
            generation,
        }
    }

    pub fn generation(&self) -> i64 {
        self.generation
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

    /// The context as associated data: `stonefly/v1/`, the purpose name, a zero byte, the tenant
    /// id and the owner id as 16 bytes each, then the generation as 8 bytes, big-endian. Fixed
    /// layout, so the same context always gives the same bytes and no two contexts share them.
    pub fn associated_data(&self) -> Vec<u8> {
        let purpose = self.purpose.as_str().as_bytes();
        let mut data = Vec::with_capacity(12 + purpose.len() + 1 + 32 + 8);
        data.extend_from_slice(b"stonefly/v1/");
        data.extend_from_slice(purpose);
        data.push(0);
        data.extend_from_slice(self.tenant.as_uuid().as_bytes());
        data.extend_from_slice(self.owner.as_bytes());
        data.extend_from_slice(&self.generation.to_be_bytes());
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

/// A sealed secret as a repository keeps it, with the generation its context was bound to, so
/// the opener can rebuild that context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSecret {
    pub sealed: SealedSecret,
    pub generation: i64,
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
