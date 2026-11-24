//! What an auth profile adds to every request of the endpoints that use it.
//!
//! Values are secrets. They live in [`SecretString`]s, which never print, and every error here
//! names the rule and the header, parameter or cookie it applies to, never the value. Names are
//! not secret: the API shows them so an operator can tell profiles apart.

use std::collections::BTreeMap;
use std::fmt;

use secrecy::{ExposeSecret, SecretString};

use crate::{ValidationError, ValidationErrors, Validator};

/// The registry of credential kinds. Each kind decides what it adds to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialKind {
    /// Fixed headers, query parameters, cookies and a bearer token, sent as stored. Covers
    /// every standard Brightcove live stream (ADR 0014). Signed-URL generators for a CDN's
    /// token scheme are later kinds.
    Static,
}

impl CredentialKind {
    pub const ALL: [Self; 1] = [Self::Static];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == raw.trim())
            .ok_or_else(|| ValidationError::new("credential.kind", "must be one of: static"))
    }
}

impl fmt::Display for CredentialKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A credential with its secret values. Only the server's cipher and, over the agent protocol,
/// the agent that probes the endpoint ever see one.
#[derive(Debug)]
pub enum Credential {
    Static(StaticCredential),
}

impl Credential {
    pub fn kind(&self) -> CredentialKind {
        match self {
            Self::Static(_) => CredentialKind::Static,
        }
    }

    /// What the credential sets, without any value.
    pub fn summary(&self) -> CredentialSummary {
        match self {
            Self::Static(credential) => CredentialSummary::Static {
                header_names: credential.headers.keys().map(|k| k.0.clone()).collect(),
                query_parameter_names: credential
                    .query_parameters
                    .keys()
                    .map(|k| k.0.clone())
                    .collect(),
                cookie_names: credential.cookies.keys().map(|k| k.0.clone()).collect(),
                bearer_token_set: credential.bearer_token.is_some(),
            },
        }
    }
}

/// The non-secret description of a credential: which names it sets, and whether a bearer token
/// is present. Stored in clear next to the sealed credential and returned by the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSummary {
    Static {
        header_names: Vec<String>,
        query_parameter_names: Vec<String>,
        cookie_names: Vec<String>,
        bearer_token_set: bool,
    },
}

impl CredentialSummary {
    pub fn kind(&self) -> CredentialKind {
        match self {
            Self::Static { .. } => CredentialKind::Static,
        }
    }
}

const HEADERS: &str = "credential.headers";
const QUERY: &str = "credential.query_parameters";
const COOKIES: &str = "credential.cookies";
const BEARER: &str = "credential.bearer_token";

/// Headers the prober sets itself, or that would re-point or corrupt a request. `host` above
/// all: a credential must never send a request to another site than its URL names.
const RESERVED_HEADERS: [&str; 12] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "proxy-authorization",
    "proxy-connection",
    "accept-encoding",
];

/// RFC 9110 `tchar`: what a header or cookie name may contain.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

fn is_token(name: &str) -> bool {
    !name.is_empty() && name.chars().all(is_token_char)
}

/// RFC 6265 `cookie-octet`: printable ASCII except space, `"`, `,`, `;` and `\`.
fn is_cookie_octet(c: char) -> bool {
    matches!(c, '\u{21}' | '\u{23}'..='\u{2B}' | '\u{2D}'..='\u{3A}' | '\u{3C}'..='\u{5B}' | '\u{5D}'..='\u{7E}')
}

/// RFC 6750 `b64token`: `1*( ALPHA / DIGIT / "-" / "." / "_" / "~" / "+" / "/" ) *"="`.
fn is_b64token(token: &str) -> bool {
    let body = token.trim_end_matches('=');
    !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~+/".contains(c))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Name(String);

/// Fixed values added to every request: headers, query parameters, cookies and an
/// `Authorization: Bearer` token. At least one is required.
#[derive(Debug)]
pub struct StaticCredential {
    headers: BTreeMap<Name, SecretString>,
    query_parameters: BTreeMap<Name, SecretString>,
    cookies: BTreeMap<Name, SecretString>,
    bearer_token: Option<SecretString>,
}

impl StaticCredential {
    /// Per list. More than this is a configuration mistake, not a credential.
    pub const MAX_ENTRIES: usize = 20;
    const MAX_NAME_LEN: usize = 128;
    const MAX_VALUE_LEN: usize = 8192;

    /// Header names are case-insensitive and stored lowercase; query parameter and cookie names
    /// are case-sensitive and kept as given. Every problem is reported, one error per bad entry.
    pub fn new(
        headers: Vec<(String, SecretString)>,
        query_parameters: Vec<(String, SecretString)>,
        cookies: Vec<(String, SecretString)>,
        bearer_token: Option<SecretString>,
    ) -> Result<Self, ValidationErrors> {
        if headers.is_empty()
            && query_parameters.is_empty()
            && cookies.is_empty()
            && bearer_token.is_none()
        {
            return Err(ValidationError::new(
                "credential",
                "must set at least one header, query parameter, cookie or bearer token",
            )
            .into());
        }
        let mut v = Validator::default();
        let headers = collect(HEADERS, "headers", headers, header_entry, &mut v);
        let query_parameters = collect(
            QUERY,
            "query parameters",
            query_parameters,
            query_entry,
            &mut v,
        );
        let cookies = collect(COOKIES, "cookies", cookies, cookie_entry, &mut v);
        if let Some(token) = &bearer_token {
            let token = token.expose_secret();
            if token.is_empty() {
                v.push(ValidationError::new(BEARER, "must not be empty"));
            } else if !is_b64token(token) {
                v.push(ValidationError::new(
                    BEARER,
                    "must match RFC 6750 (letters, digits and -._~+/, then optional '=' padding); \
                     send other schemes as an Authorization header",
                ));
            } else if headers.keys().any(|name| name.0 == "authorization") {
                v.push(ValidationError::new(
                    BEARER,
                    "use either bearer_token or an Authorization header, not both",
                ));
            }
        }
        v.finish(|| {
            Some(Self {
                headers,
                query_parameters,
                cookies,
                bearer_token,
            })
        })
    }

    /// Header names (lowercase) and values, ordered by name.
    pub fn headers(&self) -> impl Iterator<Item = (&str, &SecretString)> {
        self.headers.iter().map(|(k, v)| (k.0.as_str(), v))
    }

    pub fn query_parameters(&self) -> impl Iterator<Item = (&str, &SecretString)> {
        self.query_parameters.iter().map(|(k, v)| (k.0.as_str(), v))
    }

    pub fn cookies(&self) -> impl Iterator<Item = (&str, &SecretString)> {
        self.cookies.iter().map(|(k, v)| (k.0.as_str(), v))
    }

    pub fn bearer_token(&self) -> Option<&SecretString> {
        self.bearer_token.as_ref()
    }
}

type EntryCheck = fn(&'static str, &str, &SecretString) -> Result<Name, ValidationError>;

fn collect(
    field: &'static str,
    plural: &str,
    entries: Vec<(String, SecretString)>,
    check: EntryCheck,
    v: &mut Validator,
) -> BTreeMap<Name, SecretString> {
    let mut out = BTreeMap::new();
    if entries.len() > StaticCredential::MAX_ENTRIES {
        v.push(ValidationError::new(
            field,
            format!(
                "at most {} {plural} are allowed",
                StaticCredential::MAX_ENTRIES
            ),
        ));
        return out;
    }
    for (raw_name, value) in entries {
        match check(field, &raw_name, &value) {
            Ok(name) if out.contains_key(&name) => v.push(ValidationError::new(
                field,
                format!("{:?} appears more than once", name.0),
            )),
            Ok(name) => {
                out.insert(name, value);
            }
            Err(error) => v.push(error),
        }
    }
    out
}

fn check_value(
    field: &'static str,
    what: &str,
    value: &str,
    allowed: impl Fn(char) -> bool,
    rule: &str,
) -> Result<(), ValidationError> {
    if value.is_empty() {
        return Err(ValidationError::new(
            field,
            format!("{what}: value must not be empty"),
        ));
    }
    if value.len() > StaticCredential::MAX_VALUE_LEN {
        return Err(ValidationError::new(
            field,
            format!(
                "{what}: value must be at most {} bytes",
                StaticCredential::MAX_VALUE_LEN
            ),
        ));
    }
    if !value.chars().all(allowed) {
        return Err(ValidationError::new(field, format!("{what}: {rule}")));
    }
    Ok(())
}

fn header_entry(
    field: &'static str,
    raw: &str,
    value: &SecretString,
) -> Result<Name, ValidationError> {
    let name = raw.trim().to_ascii_lowercase();
    if !is_token(&name) || name.len() > StaticCredential::MAX_NAME_LEN {
        return Err(ValidationError::new(
            field,
            format!(
                "header name {name:?} must be an HTTP token of 1 to 128 letters, digits and \
                 !#$%&'*+-.^_`|~"
            ),
        ));
    }
    if name == "cookie" {
        return Err(ValidationError::new(
            field,
            "set cookies in the cookies list, not as a Cookie header",
        ));
    }
    if RESERVED_HEADERS.contains(&name.as_str()) {
        return Err(ValidationError::new(
            field,
            format!(
                "header {name} is managed by the prober and cannot be set (a different Host \
                 would send the request to another site)"
            ),
        ));
    }
    check_value(
        field,
        &format!("header {name}"),
        value.expose_secret(),
        |c| c == '\t' || !c.is_control(),
        "value must not contain control characters (a line break would inject headers)",
    )?;
    Ok(Name(name))
}

fn query_entry(
    field: &'static str,
    raw: &str,
    value: &SecretString,
) -> Result<Name, ValidationError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > StaticCredential::MAX_NAME_LEN {
        return Err(ValidationError::new(
            field,
            "query parameter names must be 1 to 128 characters long",
        ));
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '&' | '=' | '#'))
    {
        return Err(ValidationError::new(
            field,
            format!(
                "query parameter name {name:?} must not contain '&', '=' or '#' or control \
                 characters"
            ),
        ));
    }
    check_value(
        field,
        &format!("query parameter {name}"),
        value.expose_secret(),
        |c| !c.is_control(),
        "value must not contain control characters",
    )?;
    Ok(Name(name.to_owned()))
}

fn cookie_entry(
    field: &'static str,
    raw: &str,
    value: &SecretString,
) -> Result<Name, ValidationError> {
    let name = raw.trim();
    if !is_token(name) || name.len() > StaticCredential::MAX_NAME_LEN {
        return Err(ValidationError::new(
            field,
            format!(
                "cookie name {name:?} must be an HTTP token of 1 to 128 letters, digits and \
                 !#$%&'*+-.^_`|~"
            ),
        ));
    }
    check_value(
        field,
        &format!("cookie {name}"),
        value.expose_secret(),
        is_cookie_octet,
        "value may contain only cookie value characters (no spaces, quotes, commas, \
         semicolons or backslashes)",
    )?;
    Ok(Name(name.to_owned()))
}
