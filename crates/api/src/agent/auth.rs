//! Agent authentication: a bearer agent token, resolved by its hash on every request.

use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use stonefly_application::agents::AgentPrincipal;

use super::{AgentError, AgentState};

/// The agent principal of the request's token. Rejects with 401 `unauthenticated` when the
/// header is missing or malformed or the token is unknown or revoked. The token itself is never
/// logged or echoed.
#[derive(Debug, Clone)]
pub(crate) struct AgentAuth(pub(crate) AgentPrincipal);

impl FromRequestParts<AgentState> for AgentAuth {
    type Rejection = AgentError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AgentState,
    ) -> Result<Self, Self::Rejection> {
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer)
            .ok_or(AgentError::Unauthenticated)?;
        state
            .tokens
            .authenticate(token)
            .await?
            .map(Self)
            .ok_or(AgentError::Unauthenticated)
    }
}

/// The token of an `Authorization: Bearer <token>` value; the scheme is case-insensitive
/// (RFC 9110).
fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::bearer;

    #[test]
    fn only_a_bearer_scheme_with_a_token_is_accepted() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer  abc "), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("Bearer"), None);
    }
}
