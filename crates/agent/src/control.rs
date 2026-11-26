//! The control-plane port: the routes of the agent protocol an agent calls (`/agent/v1`, ADR
//! 0013), and its HTTP adapter.
//!
//! The adapter is a plain HTTP client for one trusted address, the agent listener. Stream URLs
//! never go through it: they go through the hardened fetcher of `stonefly-infra-http`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, LOCATION};
use reqwest::{Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
use stonefly_domain::agents::has_agent_token_form;
use stonefly_protocol::{
    AssignmentsResponse, BatchReceipt, DeregisterRequest, ObservationBatch, PATH_PREFIX,
    ProbeTestResult, Problem, RegisterRequest, RegisterResponse, StaleGeneration,
};
use url::Url;
use uuid::Uuid;

/// What an agent asks the control plane.
#[async_trait]
pub trait ControlPlane: Send + Sync {
    /// `POST /agent/v1/register`.
    async fn register(&self, request: &RegisterRequest) -> Result<RegisterResponse, ControlError>;

    /// `GET /agent/v1/assignments`: the long poll, which is also the heartbeat.
    async fn assignments(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError>;

    /// `POST /agent/v1/observations`.
    async fn observations(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError>;

    /// `POST /agent/v1/probe-tests/{id}/result?agent_id=`.
    async fn probe_test_result(
        &self,
        agent_id: Uuid,
        test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError>;

    /// `POST /agent/v1/deregister`: the agent stops, and its endpoints move at the engine's
    /// next pass. Answered 204, again 204 when repeated.
    async fn deregister(&self, request: &DeregisterRequest) -> Result<(), ControlError>;
}

/// The query of one assignments poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollQuery {
    pub agent_id: Uuid,
    /// The version of the set the agent holds; `None` asks for the whole set. Opaque: the
    /// server's own text, sent back as it came (it may hold `+`, encoded as `%2B`).
    pub version: Option<String>,
    /// The agent's clock minus the server's, as last measured.
    pub clock_offset_ms: Option<i64>,
    /// How long the call may wait for its answer: past the longest the server holds a poll
    /// ([`crate::link::poll_timeout_for`]).
    pub timeout: Duration,
}

/// Why a call failed, by what the agent does about it.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ControlError {
    /// 401: the agent token is wrong or revoked. Nothing works until an operator fixes it.
    #[error("the agent token was refused (401 unauthenticated): it is wrong or revoked")]
    Unauthenticated,
    /// 404 `unknown_agent`: register again, then repeat the call.
    #[error("the control plane does not know this agent (404 unknown_agent)")]
    UnknownAgent,
    /// 429 `too_many_agents`: a registration refused because the agent token already has as
    /// many live agents as the server allows. Try again with backoff: agents that stopped
    /// without deregistering age out one liveness timeout after their last request.
    #[error(
        "the agent token already has as many live agents as the control plane allows \
         (429 too_many_agents): {0}"
    )]
    TooManyAgents(String),
    /// 409 `stale_generation`: stop the fenced sessions; the rest of the batch was stored.
    #[error("stale generation: {} endpoint(s) fenced", .0.fenced.len())]
    StaleGeneration(Box<StaleGeneration>),
    /// 413: nothing was stored; send it in smaller batches.
    #[error("the batch is too large (413 payload_too_large): {0}")]
    TooLarge(String),
    /// Any other refusal of the request itself (400, 404, 409, 422): sending it again cannot
    /// help.
    #[error("the control plane refused the request ({status} {code}): {detail}")]
    Refused {
        status: u16,
        code: String,
        detail: String,
    },
    /// No answer, or one saying to try later (5xx, 408, 429): try again with backoff.
    #[error("the control plane is unavailable: {0}")]
    Unavailable(String),
}

/// The agent token: `sfa_` and 64 lowercase hexadecimal characters (ADR 0013). Never shown:
/// `Debug` hides it, and nothing formats it.
#[derive(Clone)]
pub struct AgentToken(SecretString);

impl AgentToken {
    /// Checks the form, after trimming the white space a token file usually ends with. The
    /// error never quotes the value.
    pub fn parse(raw: &SecretString) -> Result<Self, InvalidToken> {
        let trimmed = raw.expose_secret().trim();
        if has_agent_token_form(trimmed) {
            Ok(Self(SecretString::from(trimmed)))
        } else {
            Err(InvalidToken)
        }
    }

    fn header(&self) -> Result<HeaderValue, InvalidToken> {
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.0.expose_secret()))
            .map_err(|_| InvalidToken)?;
        value.set_sensitive(true);
        Ok(value)
    }
}

impl fmt::Debug for AgentToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AgentToken([redacted])")
    }
}

/// A token not of the agent token's form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "the agent token is not of the form sfa_ followed by 64 lowercase hexadecimal characters, \
     as `stonefly-server agent-token create` prints it"
)]
pub struct InvalidToken;

/// The HTTP adapter of [`ControlPlane`].
pub struct HttpControlPlane {
    client: reqwest::Client,
    base: Url,
    token: AgentToken,
    request_timeout: Duration,
}

impl fmt::Debug for HttpControlPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpControlPlane")
            .field("base", &self.base.as_str())
            .field("request_timeout", &self.request_timeout)
            .finish_non_exhaustive()
    }
}

/// Why the control-plane client could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("the control plane URL must be http or https with a host, without user information")]
    BadUrl,
    #[error("the HTTP client could not be built: {0}")]
    Client(String),
}

impl HttpControlPlane {
    /// `base` is the agent listener's address (`http://stonefly-agent-api:8081`). Calls other
    /// than the long poll time out after `request_timeout`; the long poll after its query's
    /// timeout, which the link derives from the liveness timeout the server stated, so that
    /// it outlasts the server's hold (10 s by default).
    pub fn new(
        base: Url,
        token: AgentToken,
        request_timeout: Duration,
    ) -> Result<Self, ClientError> {
        let usable = matches!(base.scheme(), "http" | "https")
            && base.host_str().is_some()
            && base.username().is_empty()
            && base.password().is_none();
        if !usable {
            return Err(ClientError::BadUrl);
        }
        let client = reqwest::Client::builder()
            .user_agent(concat!("stonefly-agent/", env!("CARGO_PKG_VERSION")))
            // The agent listener is reached directly, never through a proxy from the
            // environment, which would see the token and the opened credentials.
            .no_proxy()
            // Never followed: a 302 or 303 turns POST /observations into a GET whose answer
            // would read as a receipt for a batch never stored, and a 307 would post the
            // batch and the token wherever the Location says. The address is configured, so
            // a redirect means it is wrong; the call fails saying so.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| ClientError::Client(error.without_url().to_string()))?;
        Ok(Self {
            client,
            base,
            token,
            request_timeout,
        })
    }

    fn url(&self, path: &str) -> Result<Url, ControlError> {
        self.base
            .join(&format!("{PATH_PREFIX}{path}"))
            .map_err(|error| ControlError::Unavailable(format!("bad control plane URL: {error}")))
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Option<T>, ControlError> {
        let authorization = self.token.header().map_err(|error| ControlError::Refused {
            status: 0,
            code: "invalid_token".to_owned(),
            detail: error.to_string(),
        })?;
        let mut request = self
            .client
            .request(method, url)
            .timeout(timeout)
            .header(AUTHORIZATION, authorization);
        if let Some(body) = body {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| ControlError::Unavailable(describe(&error)))?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            return Err(redirected(status, location.as_deref()));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| ControlError::Unavailable(describe(&error)))?;
        if status == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if status.is_success() {
            return serde_json::from_slice(&bytes).map(Some).map_err(|error| {
                ControlError::Unavailable(format!("an answer this agent cannot read: {error}"))
            });
        }
        Err(refusal(status, &bytes))
    }
}

fn describe(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// A redirect from the control plane: never followed, and sending again cannot help.
fn redirected(status: StatusCode, location: Option<&str>) -> ControlError {
    // Cut: the detail is logged, and whatever answered may not be the control plane.
    let to = location.map_or_else(String::new, |location| {
        format!(" to {}", location.chars().take(200).collect::<String>())
    });
    ControlError::Refused {
        status: status.as_u16(),
        code: "redirect".to_owned(),
        detail: format!(
            "the control plane answered with a redirect{to}, which the agent never follows: \
             check STONEFLY_AGENT_CONTROL_PLANE_URL (http where only https is served?)"
        ),
    }
}

/// What a refused request means for the agent, from its status and problem document.
fn refusal(status: StatusCode, body: &[u8]) -> ControlError {
    let problem: Option<Problem> = serde_json::from_slice(body).ok();
    let code = problem
        .as_ref()
        .map(|problem| problem.code.clone())
        .unwrap_or_default();
    let detail = problem
        .as_ref()
        .and_then(|problem| problem.detail.clone())
        .unwrap_or_else(|| status.canonical_reason().unwrap_or_default().to_owned());
    match (status.as_u16(), code.as_str()) {
        (401, _) => ControlError::Unauthenticated,
        (404, "unknown_agent") => ControlError::UnknownAgent,
        (409, "stale_generation") => match serde_json::from_slice::<StaleGeneration>(body) {
            Ok(stale) => ControlError::StaleGeneration(Box::new(stale)),
            Err(error) => ControlError::Unavailable(format!(
                "a stale_generation answer this agent cannot read: {error}"
            )),
        },
        (413, _) => ControlError::TooLarge(detail),
        (429, "too_many_agents") => ControlError::TooManyAgents(detail),
        (408 | 429 | 500..=599, _) => {
            ControlError::Unavailable(format!("{} {code}: {detail}", status.as_u16()))
        }
        (other, _) => ControlError::Refused {
            status: other,
            code,
            detail,
        },
    }
}

fn json(value: &impl Serialize) -> Result<Vec<u8>, ControlError> {
    serde_json::to_vec(value).map_err(|error| ControlError::Refused {
        status: 0,
        code: "unserialisable".to_owned(),
        detail: error.to_string(),
    })
}

fn required<T>(answer: Option<T>) -> Result<T, ControlError> {
    answer.ok_or_else(|| ControlError::Unavailable("an empty answer where one was due".to_owned()))
}

#[async_trait]
impl ControlPlane for HttpControlPlane {
    async fn register(&self, request: &RegisterRequest) -> Result<RegisterResponse, ControlError> {
        let url = self.url("/register")?;
        let answer = self
            .call(
                Method::POST,
                url,
                Some(json(request)?),
                self.request_timeout,
            )
            .await?;
        required(answer)
    }

    async fn assignments(&self, query: &PollQuery) -> Result<AssignmentsResponse, ControlError> {
        let mut url = self.url("/assignments")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("agent_id", &query.agent_id.to_string());
            if let Some(version) = &query.version {
                pairs.append_pair("version", version);
            }
            if let Some(offset) = query.clock_offset_ms {
                pairs.append_pair("clock_offset_ms", &offset.to_string());
            }
        }
        let answer = self.call(Method::GET, url, None, query.timeout).await?;
        required(answer)
    }

    async fn observations(&self, batch: &ObservationBatch) -> Result<BatchReceipt, ControlError> {
        let url = self.url("/observations")?;
        let answer = self
            .call(Method::POST, url, Some(json(batch)?), self.request_timeout)
            .await?;
        required(answer)
    }

    async fn probe_test_result(
        &self,
        agent_id: Uuid,
        test: Uuid,
        result: &ProbeTestResult,
    ) -> Result<(), ControlError> {
        let mut url = self.url(&format!("/probe-tests/{test}/result"))?;
        url.query_pairs_mut()
            .append_pair("agent_id", &agent_id.to_string());
        self.call::<serde_json::Value>(Method::POST, url, Some(json(result)?), self.request_timeout)
            .await
            .map(|_| ())
    }

    async fn deregister(&self, request: &DeregisterRequest) -> Result<(), ControlError> {
        let url = self.url("/deregister")?;
        self.call::<serde_json::Value>(
            Method::POST,
            url,
            Some(json(request)?),
            self.request_timeout,
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use super::*;

    #[test]
    fn a_token_must_have_the_agent_token_form_and_never_shows() {
        let good = format!("sfa_{}\n", "0123456789abcdef".repeat(4));
        let token = AgentToken::parse(&SecretString::from(good.clone())).unwrap();
        assert_eq!(format!("{token:?}"), "AgentToken([redacted])");
        let header = token.header().unwrap();
        assert!(header.is_sensitive());
        assert_eq!(header.to_str().unwrap(), format!("Bearer {}", good.trim()));
        for bad in [
            "",
            "sfa_",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            &format!("sfa_{}", "0123456789ABCDEF".repeat(4)),
            &format!("sfa_{}0", "0123456789abcdef".repeat(4)),
        ] {
            let err = AgentToken::parse(&SecretString::from(bad)).unwrap_err();
            assert!(!err.to_string().contains("0123456789"), "{err}");
        }
    }

    #[test]
    fn refusals_map_to_what_the_agent_does() {
        let problem = |status: u16, code: &str| {
            serde_json::to_vec(&Problem::new(status, code, "detail")).unwrap()
        };
        let cases = [
            (401, problem(401, "unauthenticated"), "Unauthenticated"),
            (404, problem(404, "unknown_agent"), "UnknownAgent"),
            (404, problem(404, "not_found"), "Refused"),
            (409, problem(409, "conflict"), "Refused"),
            (409, b"{}".to_vec(), "Refused"),
            (413, problem(413, "payload_too_large"), "TooLarge"),
            (422, problem(422, "invalid_report"), "Refused"),
            (429, Vec::new(), "Unavailable"),
            (429, problem(429, "too_many_agents"), "TooManyAgents"),
            (503, problem(503, "unavailable"), "Unavailable"),
            (502, b"<html>".to_vec(), "Unavailable"),
        ];
        for (status, body, expected) in cases {
            let error = refusal(StatusCode::from_u16(status).unwrap(), &body);
            let name = format!("{error:?}");
            assert!(name.starts_with(expected), "{status}: {name}");
        }
        let stale = serde_json::to_vec(&StaleGeneration::new(
            vec![stonefly_protocol::FencedEndpoint {
                endpoint_id: Uuid::from_u128(7),
                current_generation: Some(3),
            }],
            BatchReceipt::default(),
        ))
        .unwrap();
        let ControlError::StaleGeneration(fenced) = refusal(StatusCode::CONFLICT, &stale) else {
            panic!("not stale");
        };
        assert_eq!(fenced.fenced[0].current_generation, Some(3));
        let unreadable = refusal(
            StatusCode::CONFLICT,
            br#"{"status":409,"code":"stale_generation"}"#,
        );
        assert!(matches!(unreadable, ControlError::Unavailable(_)));
    }

    #[test]
    fn only_a_plain_http_or_https_url_is_accepted() {
        let token =
            AgentToken::parse(&SecretString::from(format!("sfa_{}", "a".repeat(64)))).unwrap();
        for bad in ["ftp://host:8081", "http://user:pw@host:8081", "unix:/tmp/x"] {
            let url = Url::parse(bad).unwrap();
            assert!(
                HttpControlPlane::new(url, token.clone(), Duration::from_secs(1)).is_err(),
                "{bad}"
            );
        }
        let client = HttpControlPlane::new(
            Url::parse("http://stonefly-agent-api:8081").unwrap(),
            token,
            Duration::from_secs(10),
        )
        .unwrap();
        let shown = format!("{client:?}");
        assert!(!shown.contains("aaaa"), "{shown}");
        assert_eq!(
            client.url("/register").unwrap().as_str(),
            "http://stonefly-agent-api:8081/agent/v1/register"
        );
    }
}
