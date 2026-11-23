use stonefly_domain::ValidationError;
use stonefly_domain::identity::Forbidden;

use crate::ports::RepoError;

/// Why a use case did not complete. The transport layer maps each variant to one response.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Validation(#[from] ValidationError),

    #[error(transparent)]
    Forbidden(#[from] Forbidden),

    #[error("{entity} not found")]
    NotFound { entity: &'static str },

    #[error("conflict: {0}")]
    Conflict(String),

    /// A dependency (database, provider) cannot be reached right now. Retrying may succeed.
    #[error("dependency unavailable")]
    Unavailable(#[source] RepoError),

    /// A bug or corrupt data. Not retryable.
    #[error("internal error")]
    Internal(#[source] RepoError),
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
