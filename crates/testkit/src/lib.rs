//! Test doubles for the application ports, and the fake origin.
//!
//! Every fake is deterministic and in memory. Tests that need a real database use the
//! PostgreSQL adapters against a disposable database instead. `origin`, behind the `origin`
//! feature, is the synthetic live HLS origin that the integration tests, the kind checks and
//! `stonefly-testorigin` serve.

#[cfg(feature = "origin")]
pub mod origin;

mod agents;
mod alerting;
mod cipher;
mod monitoring;
mod status;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};
use secrecy::SecretString;
use stonefly_application::audit::AuditEntry;
use stonefly_application::ports::{
    Clock, DependencyCheck, EntropyUnavailable, IdGenerator, InsertOutcome, RepoError,
    SIGNING_SECRET_PREFIX, SigningSecretGenerator, TenantRepository, TokenHash, TokenMinter,
    UserRepository,
};
use stonefly_domain::identity::{Email, Tenant, TenantId, TenantSlug, User, UserId};
use uuid::Uuid;

pub use agents::{InMemoryAgentStore, StoredEndpoint};
pub use alerting::{FakeNotifier, FixedExpectations, InMemoryAlertingStore};
pub use cipher::FakeCipher;
pub use monitoring::InMemoryMonitoringStore;
pub use status::{FakeStatusFeed, InMemoryStatusStore};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unavailable() -> RepoError {
    RepoError::Unavailable("fake store switched off".into())
}

/// A clock that only moves when told to.
#[derive(Debug)]
pub struct FixedClock(Mutex<Timestamp>);

impl FixedClock {
    pub fn at(now: Timestamp) -> Self {
        Self(Mutex::new(now))
    }

    /// 2027-01-15T08:00:00Z, a fixed point far from any daylight saving change.
    pub fn default_start() -> Self {
        Self::at(Timestamp::constant(1_800_000_000, 0))
    }

    pub fn advance(&self, by: SignedDuration) {
        let mut now = lock(&self.0);
        *now += by;
    }
}

impl Clock for FixedClock {
    fn now(&self) -> Timestamp {
        *lock(&self.0)
    }
}

/// Ids 1, 2, 3 and so on, as UUIDs, so tests can name them.
#[derive(Debug, Default)]
pub struct SequentialIds(AtomicU64);

impl SequentialIds {
    /// Ids counting up from `n + 1`, for a service whose first id a test names (the agent
    /// service mints agent ids, so `starting_after(0xa0)` makes the first agent `0xa1`).
    pub fn starting_after(n: u64) -> Self {
        Self(AtomicU64::new(n))
    }
}

impl IdGenerator for SequentialIds {
    fn new_id(&self) -> Uuid {
        Uuid::from_u128(u128::from(self.0.fetch_add(1, Ordering::SeqCst) + 1))
    }
}

/// Agent tokens of the real form, `sfa_` and 64 hexadecimal characters, counting up from
/// `sfa_00..01`, so tests can present a token they know. The "hash" folds every byte of the
/// whole string into 32, so tokens that differ anywhere, prefix included, are told apart, and
/// it can be computed again in a test. Not a hash: test only.
#[derive(Debug, Default)]
pub struct FakeTokenMinter(AtomicU64);

impl TokenMinter for FakeTokenMinter {
    fn mint(&self) -> Result<SecretString, EntropyUnavailable> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(SecretString::from(format!("sfa_{n:064x}")))
    }

    fn hash(&self, token: &str) -> TokenHash {
        let mut hash = [0_u8; 32];
        for (i, byte) in token.bytes().enumerate() {
            let slot = &mut hash[i % 32];
            *slot = slot.rotate_left(3) ^ byte;
        }
        TokenHash(hash)
    }
}

/// Webhook signing secrets of the real form, `sfws_` and 64 hexadecimal characters, counting
/// up from a base no other test value shares (`sfws_5160..01`), so a test can look for each one
/// it was shown in every response and stored row.
#[derive(Debug, Default)]
pub struct FakeSigningSecrets(AtomicU64);

impl FakeSigningSecrets {
    /// The `n`th secret this generator makes, counting from 1.
    pub fn nth(n: u64) -> String {
        format!("{SIGNING_SECRET_PREFIX}5160{n:060x}")
    }
}

impl SigningSecretGenerator for FakeSigningSecrets {
    fn generate(&self) -> Result<SecretString, EntropyUnavailable> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(SecretString::from(Self::nth(n)))
    }
}

/// Tenants, users and audit entries in memory, behaving like the PostgreSQL adapters
/// (uniqueness on tenant slug and on email within a tenant). `set_available(false)` makes every
/// call fail as an outage would.
#[derive(Debug)]
pub struct InMemoryIdentityStore {
    tenants: Mutex<HashMap<TenantId, Tenant>>,
    users: Mutex<HashMap<UserId, User>>,
    audit: Mutex<Vec<AuditEntry>>,
    available: AtomicBool,
}

impl Default for InMemoryIdentityStore {
    fn default() -> Self {
        Self {
            tenants: Mutex::default(),
            users: Mutex::default(),
            audit: Mutex::default(),
            available: AtomicBool::new(true),
        }
    }
}

impl InMemoryIdentityStore {
    pub fn set_available(&self, available: bool) {
        self.available.store(available, Ordering::SeqCst);
    }

    pub fn audit_entries(&self) -> Vec<AuditEntry> {
        lock(&self.audit).clone()
    }

    pub fn tenant_count(&self) -> usize {
        lock(&self.tenants).len()
    }

    pub fn user_count(&self) -> usize {
        lock(&self.users).len()
    }

    fn ensure_available(&self) -> Result<(), RepoError> {
        if self.available.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

#[async_trait]
impl TenantRepository for InMemoryIdentityStore {
    async fn find_by_slug(&self, slug: &TenantSlug) -> Result<Option<Tenant>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.tenants)
            .values()
            .find(|t| t.slug() == slug)
            .cloned())
    }

    async fn insert(
        &self,
        tenant: &Tenant,
        audit: &AuditEntry,
    ) -> Result<InsertOutcome, RepoError> {
        self.ensure_available()?;
        let mut tenants = lock(&self.tenants);
        if tenants.values().any(|t| t.slug() == tenant.slug()) {
            return Ok(InsertOutcome::AlreadyExists);
        }
        tenants.insert(tenant.id(), tenant.clone());
        lock(&self.audit).push(audit.clone());
        Ok(InsertOutcome::Inserted)
    }
}

#[async_trait]
impl UserRepository for InMemoryIdentityStore {
    async fn get(&self, tenant: TenantId, id: UserId) -> Result<Option<User>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.users)
            .get(&id)
            .filter(|u| u.tenant_id() == tenant)
            .cloned())
    }

    async fn find_by_email(
        &self,
        tenant: TenantId,
        email: &Email,
    ) -> Result<Option<User>, RepoError> {
        self.ensure_available()?;
        Ok(lock(&self.users)
            .values()
            .find(|u| u.tenant_id() == tenant && u.email() == email)
            .cloned())
    }

    async fn insert(&self, user: &User, audit: &AuditEntry) -> Result<InsertOutcome, RepoError> {
        self.ensure_available()?;
        let mut users = lock(&self.users);
        if users
            .values()
            .any(|u| u.tenant_id() == user.tenant_id() && u.email() == user.email())
        {
            return Ok(InsertOutcome::AlreadyExists);
        }
        users.insert(user.id(), user.clone());
        lock(&self.audit).push(audit.clone());
        Ok(InsertOutcome::Inserted)
    }
}

/// A readiness dependency whose health the test controls.
#[derive(Debug)]
pub struct SwitchableCheck {
    name: &'static str,
    healthy: AtomicBool,
}

impl SwitchableCheck {
    pub fn healthy(name: &'static str) -> Self {
        Self {
            name,
            healthy: AtomicBool::new(true),
        }
    }

    pub fn set_healthy(&self, healthy: bool) {
        self.healthy.store(healthy, Ordering::SeqCst);
    }
}

#[async_trait]
impl DependencyCheck for SwitchableCheck {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn check(&self) -> Result<(), RepoError> {
        if self.healthy.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}
