use stonefly_domain::identity::Forbidden;
use stonefly_domain::{ValidationError, ValidationErrors};

use crate::ports::{CipherError, RepoError};

/// Why a use case did not complete. The transport layer maps each variant to one response.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    /// One or more inputs break a rule; every one is listed.
    #[error(transparent)]
    Validation(ValidationErrors),

    #[error(transparent)]
    Forbidden(#[from] Forbidden),

    #[error("{entity} not found")]
    NotFound { entity: &'static str },

    /// The caller's copy is stale: someone else saved a newer version since it was read.
    #[error("the {entity} was changed since it was read: version {current} is current")]
    VersionConflict { entity: &'static str, current: i64 },

    #[error("conflict: {0}")]
    Conflict(String),

    /// The tenant already has as many probe tests waiting for or running on an agent as it
    /// may. Retrying once one finishes (within seconds) succeeds.
    #[error("the tenant already has {limit} probe tests open")]
    TooManyProbeTests { limit: u32 },

    /// A secret could not be sealed or opened. Never carries the secret.
    #[error("secret handling failed")]
    Secrets(#[source] CipherError),

    /// A dependency (database, provider) cannot be reached right now. Retrying may succeed.
    #[error("dependency unavailable")]
    Unavailable(#[source] RepoError),

    /// A bug or corrupt data. Not retryable.
    #[error("internal error")]
    Internal(#[source] RepoError),
}

impl From<ValidationError> for AppError {
    fn from(err: ValidationError) -> Self {
        Self::Validation(err.into())
    }
}

impl From<ValidationErrors> for AppError {
    fn from(errors: ValidationErrors) -> Self {
        Self::Validation(errors)
    }
}

impl From<CipherError> for AppError {
    fn from(err: CipherError) -> Self {
        Self::Secrets(err)
    }
}

impl From<RepoError> for AppError {
    fn from(err: RepoError) -> Self {
        match err {
            RepoError::Unavailable(_) => Self::Unavailable(err),
            RepoError::Conflict(ref what) => Self::Conflict(what.clone()),
            RepoError::Corrupt(_) | RepoError::Other(_) => Self::Internal(err),
        }
    }
}
