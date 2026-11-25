//! Agent authentication: a bearer agent token, resolved by its hash on every request.

use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use stonefly_application::agents::AgentPrincipal;
use stonefly_domain::agents::has_agent_token_form;

use super::{AgentError, AgentState};

/// The agent principal of the request's token. Rejects with 401 `unauthenticated` when the
/// header is missing or malformed, the token is not of the agent token's form, or it is unknown
/// or revoked: one answer for all, so a caller learns nothing from which. The token itself is
/// never logged or echoed.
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
            .and_then(agent_token)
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

/// The agent token of an `Authorization` header value: a bearer token that has the agent
/// token's form (`sfa_` and 64 lowercase hexadecimal characters). Checked before the lookup,
/// so a string of any other form costs no query and gets the same answer as an unknown token.
fn agent_token(value: &str) -> Option<&str> {
    bearer(value).filter(|token| has_agent_token_form(token))
}

#[cfg(test)]
mod tests {
    use super::{agent_token, bearer};

    #[test]
    fn only_a_bearer_scheme_with_a_token_is_accepted() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer  abc "), Some("abc"));
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("Bearer"), None);
    }

    /// Only a token of the agent token's form reaches the lookup: anything else is refused here,
    /// like an unknown token, without touching the store.
    #[test]
    fn only_a_token_of_the_agent_token_form_is_looked_up() {
        let token = format!("sfa_{}", "0123456789abcdef".repeat(4));
        assert_eq!(
            agent_token(&format!("Bearer {token}")),
            Some(token.as_str())
        );
        assert_eq!(
            agent_token(&format!("bearer  {token} ")),
            Some(token.as_str())
        );
        for header in [
            format!("Bearer {}", &token[4..]),
            format!("Bearer {}", token.to_uppercase()),
            format!("Bearer {}", &token[..67]),
            format!("Bearer {token}0"),
            "Bearer agent-token-1".to_owned(),
            format!("Basic {token}"),
        ] {
            assert_eq!(agent_token(&header), None, "{header}");
        }
    }
}
