use stonefly_application::ports::RepoError;
use stonefly_domain::ValidationError;

/// SQLSTATE classes that mean "the database cannot serve us right now".
/// 08: connection exception, 53: insufficient resources, 57: operator intervention
/// (shutdown, statement timeout, cancel).
const UNAVAILABLE_CLASSES: [&str; 3] = ["08", "53", "57"];

/// `transaction_timeout`: the server ended a transaction that ran past its bound (and closed
/// its session). Nothing of it was written, so the caller retries, as after any outage.
const TRANSACTION_TIMEOUT: &str = "25P04";

pub(crate) fn map_sqlx(err: sqlx::Error) -> RepoError {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "sqlx::Error is non_exhaustive; everything unlisted is an unexpected storage error"
    )]
    match &err {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::WorkerCrashed => RepoError::Unavailable(Box::new(err)),
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            RepoError::Conflict(db.message().to_owned())
        }
        sqlx::Error::Database(db)
            if db.code().is_some_and(|code| {
                code == TRANSACTION_TIMEOUT
                    || UNAVAILABLE_CLASSES.iter().any(|c| code.starts_with(c))
            }) =>
        {
            RepoError::Unavailable(Box::new(err))
        }
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => {
            RepoError::Corrupt(Box::new(err))
        }
        _ => RepoError::Other(Box::new(err)),
    }
}

/// A stored value that no longer passes the domain rules.
pub(crate) fn corrupt(err: ValidationError) -> RepoError {
    RepoError::Corrupt(Box::new(err))
}
