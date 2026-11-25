//! What an auth profile adds to every request of the endpoints that use it.
//!
//! Values are secrets. They live in [`SecretString`]s, which never print. Names are not secret
//! once accepted (the API shows them so an operator can tell profiles apart), but a rejected one
//! may be: a pasted `X-Token: value` lands in the name. So every error here names an entry by
//! its position in the list as sent (`header 2`), never by its name or value.

use std::collections::BTreeMap;
use std::fmt;

use secrecy::{ExposeSecret, SecretString};

use crate::{ValidationError, ValidationErrors, Validator};

/// The registry of credential kinds. Each kind decides what it adds to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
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

/// Headers a credential may not set. Some the prober sets itself or would corrupt the request
/// (framing, hop-by-hop, encoding). The rest route it: `host` above all, and the forwarding and
/// rewrite headers some CDNs and origins honour, which could make a request (and the credential
/// riding on it) reach another site or path than its URL names. The method override headers turn
/// a GET into something else at origins that honour them. Lowercase. The fetcher's request
/// setters refuse the same list, so no credential scheme of any kind can set one either.
pub const RESERVED_HEADERS: [&str; 24] = [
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
    "forwarded",
    "x-forwarded-host",
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-port",
    "x-original-url",
    "x-original-host",
    "x-rewrite-url",
    "x-host",
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
];

// The grammar of the names a credential sets, in one copy: the auth-profile validation below
// and the fetcher's request setters, which every credential scheme writes through, both apply
// it, so a name one takes the other takes. Each judges a name as given; the validation here
// trims surrounding whitespace first.

/// The longest name of a header, query parameter or cookie a credential may set.
pub const MAX_NAME_LEN: usize = 128;

/// How a name a credential sets breaks its grammar. Holds nothing of the name: a refused name
/// may be a value written where the name belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    /// Empty, or longer than [`MAX_NAME_LEN`].
    Length,
    /// Holds a character its grammar does not allow.
    Character,
}

/// The grammar of a header name: an RFC 9110 token of 1 to [`MAX_NAME_LEN`] bytes. Header names
/// are case-insensitive and the grammar does not depend on case.
pub fn check_header_name(name: &str) -> Result<(), NameError> {
    check_token_name(name)
}

/// The grammar of a cookie name: an RFC 9110 token of 1 to [`MAX_NAME_LEN`] bytes, as RFC 6265
/// requires, so a name cannot end the cookie or start another.
pub fn check_cookie_name(name: &str) -> Result<(), NameError> {
    check_token_name(name)
}

/// The grammar of a query parameter name: 1 to [`MAX_NAME_LEN`] characters, none of them a
/// control character, `&`, `=` or `#`, so a name cannot carry a value, another parameter or a
/// fragment of its own.
pub fn check_query_name(name: &str) -> Result<(), NameError> {
    if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
        return Err(NameError::Length);
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '&' | '=' | '#'))
    {
        return Err(NameError::Character);
    }
    Ok(())
}

fn check_token_name(name: &str) -> Result<(), NameError> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(NameError::Length);
    }
    if !name.chars().all(is_token_char) {
        return Err(NameError::Character);
    }
    Ok(())
}

/// RFC 9110 `tchar`: what a header or cookie name may contain.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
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
        let headers = collect(HEADERS, "header", "headers", headers, header_entry, &mut v);
        let query_parameters = collect(
            QUERY,
            "query parameter",
            "query parameters",
            query_parameters,
            query_entry,
            &mut v,
        );
        let cookies = collect(COOKIES, "cookie", "cookies", cookies, cookie_entry, &mut v);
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

    /// A credential as it was sealed, trusted because it passed [`Self::new`] then: a rule
    /// tightened since (a header newly reserved) must not make it unreadable. Only the code that
    /// opens sealed credentials calls this.
    pub fn restore(
        headers: Vec<(String, SecretString)>,
        query_parameters: Vec<(String, SecretString)>,
        cookies: Vec<(String, SecretString)>,
        bearer_token: Option<SecretString>,
    ) -> Self {
        let named = |entries: Vec<(String, SecretString)>| {
            entries
                .into_iter()
                .map(|(name, value)| (Name(name), value))
                .collect()
        };
        Self {
            headers: named(headers),
            query_parameters: named(query_parameters),
            cookies: named(cookies),
            bearer_token,
        }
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

/// Checks one entry: its 1-based position in the list as sent, its name and its value.
type EntryCheck = fn(&'static str, usize, &str, &SecretString) -> Result<Name, ValidationError>;

fn collect(
    field: &'static str,
    what: &str,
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
    // Where each accepted name first appeared, to name both positions of a repeat.
    let mut first_seen: BTreeMap<Name, usize> = BTreeMap::new();
    for (index, (raw_name, value)) in entries.into_iter().enumerate() {
        let position = index + 1;
        match check(field, position, &raw_name, &value) {
            Ok(name) => match first_seen.get(&name) {
                Some(first) => v.push(ValidationError::new(
                    field,
                    format!("{what} {position} has the same name as {what} {first}"),
                )),
                None => {
                    first_seen.insert(name.clone(), position);
                    out.insert(name, value);
                }
            },
            Err(error) => v.push(error),
        }
    }
    out
}

fn check_value(
    field: &'static str,
    entry: &str,
    value: &str,
    allowed: impl Fn(char) -> bool,
    rule: &str,
) -> Result<(), ValidationError> {
    if value.is_empty() {
        return Err(ValidationError::new(
            field,
            format!("{entry}: value must not be empty"),
        ));
    }
    if value.len() > StaticCredential::MAX_VALUE_LEN {
        return Err(ValidationError::new(
            field,
            format!(
                "{entry}: value must be at most {} bytes",
                StaticCredential::MAX_VALUE_LEN
            ),
        ));
    }
    if !value.chars().all(allowed) {
        return Err(ValidationError::new(field, format!("{entry}: {rule}")));
    }
    Ok(())
}

fn header_entry(
    field: &'static str,
    position: usize,
    raw: &str,
    value: &SecretString,
) -> Result<Name, ValidationError> {
    let entry = format!("header {position}");
    let name = raw.trim().to_ascii_lowercase();
    if check_header_name(&name).is_err() {
        return Err(ValidationError::new(
            field,
            format!(
                "{entry}: the name must be an HTTP token of 1 to 128 letters, digits and \
                 !#$%&'*+-.^_`|~"
            ),
        ));
    }
    if name == "cookie" {
        return Err(ValidationError::new(
            field,
            format!("{entry}: set cookies in the cookies list, not as a Cookie header"),
        ));
    }
    // The name echoed is our own constant, not the caller's text.
    if let Some(reserved) = RESERVED_HEADERS.iter().find(|reserved| **reserved == name) {
        return Err(ValidationError::new(
            field,
            format!(
                "{entry}: {reserved} is managed by the prober or routes the request, so it \
                 cannot be set (it could send the request, and the credential, to another site)"
            ),
        ));
    }
    check_value(
        field,
        &entry,
        value.expose_secret(),
        |c| c == '\t' || !c.is_control(),
        "value must not contain control characters (a line break would inject headers)",
    )?;
    Ok(Name(name))
}

fn query_entry(
    field: &'static str,
    position: usize,
    raw: &str,
    value: &SecretString,
) -> Result<Name, ValidationError> {
    let entry = format!("query parameter {position}");
    let name = raw.trim();
    match check_query_name(name) {
        Ok(()) => {}
        Err(NameError::Length) => {
            return Err(ValidationError::new(
                field,
                format!("{entry}: the name must be 1 to 128 characters long"),
            ));
        }
        Err(NameError::Character) => {
            return Err(ValidationError::new(
                field,
                format!(
                    "{entry}: the name must not contain '&', '=' or '#' or control characters \
                     (send the value separately)"
                ),
            ));
        }
    }
    check_value(
        field,
        &entry,
        value.expose_secret(),
        |c| !c.is_control(),
        "value must not contain control characters",
    )?;
    Ok(Name(name.to_owned()))
}

fn cookie_entry(
    field: &'static str,
    position: usize,
    raw: &str,
    value: &SecretString,
) -> Result<Name, ValidationError> {
    let entry = format!("cookie {position}");
    let name = raw.trim();
    if check_cookie_name(name).is_err() {
        return Err(ValidationError::new(
            field,
            format!(
                "{entry}: the name must be an HTTP token of 1 to 128 letters, digits and \
                 !#$%&'*+-.^_`|~ (send the value separately)"
            ),
        ));
    }
    check_value(
        field,
        &entry,
        value.expose_secret(),
        is_cookie_octet,
        "value may contain only cookie value characters (no spaces, quotes, commas, \
         semicolons or backslashes)",
    )?;
    Ok(Name(name.to_owned()))
}
