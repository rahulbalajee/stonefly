//! Scrubbing an endpoint's secret values out of what its agents reported, before a public read
//! returns it.
//!
//! The agent's fetcher redacts and scrubs every record it sends (ADR 0016), so this is the
//! second line, for an agent that missed one: an older or faulty build, or a field its scrub
//! does not cover, such as a playlist line quoting a tokenised URI. The server holds the
//! secrets sealed, so it can look for every one of them.
//!
//! It walks the whole stored record, not only its text fields, so it differs from the
//! fetcher's scrub in two ways: a string that is wholly a timestamp, a duration or an address
//! is left alone, and values shorter than [`MIN_SCRUBBED_CHARS`] are not looked for, so a
//! short value cannot break the record's structure. Matching is simpler too: a value is found
//! as sent or percent-encoded once (either case of hex digit, or form-encoded), comparing
//! ASCII letters without case, but not encoded twice.

use std::net::IpAddr;
use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, Credential};

use super::ProbeSecrets;
use crate::AppError;
use crate::ports::{AuthProfileRepository, Cipher};

/// What a secret value is replaced with: the word the agent's own redaction uses.
pub const REDACTED: &str = "REDACTED";

/// Values shorter than this many characters are left alone. Replacing them would garble every
/// record they occur in by chance (`200`, `m3u8`, the digits of a timing), and a value that
/// short protects nothing: it is guessed in under a million tries.
pub const MIN_SCRUBBED_CHARS: usize = 4;

/// The secret values of one credential, each also in the forms a URL carries it in, to replace
/// wherever they appear in an agent's records. It never hands a value out.
pub struct Redactor {
    /// ASCII-lowercased, longest first, so a value that contains another is replaced whole.
    needles: Vec<SecretString>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("needles", &self.needles.len())
            .finish()
    }
}

impl Redactor {
    /// A redactor with nothing to replace: the endpoint has no auth profile.
    pub fn none() -> Self {
        Self {
            needles: Vec::new(),
        }
    }

    /// The values of `credential`, as sent and as a URL encodes them.
    pub fn of(credential: &Credential) -> Self {
        let mut values: Vec<&SecretString> = Vec::new();
        match credential {
            Credential::Static(fixed) => {
                values.extend(fixed.headers().map(|(_, value)| value));
                values.extend(fixed.query_parameters().map(|(_, value)| value));
                values.extend(fixed.cookies().map(|(_, value)| value));
                values.extend(fixed.bearer_token());
            }
        }
        let mut needles: Vec<String> = Vec::new();
        for value in values {
            let value = value.expose_secret();
            if value.chars().count() < MIN_SCRUBBED_CHARS {
                continue;
            }
            // A query value reaches the URL percent-encoded, and in a form-encoded query with
            // its spaces as `+`. Lowercase: matching ignores ASCII case, which also covers
            // either case of hex digit.
            needles.push(value.to_ascii_lowercase());
            for space_as_plus in [false, true] {
                needles.push(percent_encoded(value, space_as_plus).to_ascii_lowercase());
            }
        }
        needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        needles.dedup();
        Self {
            needles: needles.into_iter().map(SecretString::from).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    /// Replaces every secret value in every string of `record`. A string that is wholly a
    /// timestamp, a duration or an address is the record's structure, not text anyone
    /// wrote: it is left alone, so a short numeric value cannot break a record's times.
    pub fn scrub(&self, record: &mut Value) {
        if self.needles.is_empty() {
            return;
        }
        match record {
            Value::String(text) => {
                if let Some(scrubbed) = self.scrub_text(text) {
                    *text = scrubbed;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.scrub(item);
                }
            }
            Value::Object(fields) => {
                for value in fields.values_mut() {
                    self.scrub(value);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// `text` with every secret value replaced, `None` when it holds none (or is structure).
    fn scrub_text(&self, text: &str) -> Option<String> {
        let lowered = text.to_ascii_lowercase();
        let found = self
            .needles
            .iter()
            .any(|needle| lowered.contains(needle.expose_secret()));
        if !found || is_structure(text) {
            return None;
        }
        let mut scrubbed = text.to_owned();
        for needle in &self.needles {
            if let Some(replaced) = replace_ignoring_ascii_case(&scrubbed, needle.expose_secret()) {
                scrubbed = replaced;
            }
        }
        Some(scrubbed)
    }
}

/// `text` with every occurrence of `needle` (lowercase) replaced, letters compared without
/// ASCII case; `None` without one. Lowercasing ASCII keeps every byte where it was, so the
/// positions found in the lowered text are the original's.
fn replace_ignoring_ascii_case(text: &str, needle: &str) -> Option<String> {
    let lowered = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    let mut found = false;
    for (start, _) in lowered.match_indices(needle) {
        out.push_str(text.get(rest..start).unwrap_or_default());
        out.push_str(REDACTED);
        rest = start + needle.len();
        found = true;
    }
    if !found {
        return None;
    }
    out.push_str(text.get(rest..).unwrap_or_default());
    Some(out)
}

/// Whether `text` is wholly one of the structural strings a record holds.
fn is_structure(text: &str) -> bool {
    text.parse::<jiff::Timestamp>().is_ok()
        || text.parse::<jiff::SignedDuration>().is_ok()
        || text.parse::<IpAddr>().is_ok()
}

/// `value` with every byte other than an RFC 3986 unreserved character percent-encoded.
fn percent_encoded(value: &str, space_as_plus: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' if space_as_plus => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Builds the [`Redactor`] of an auth profile for the public reads of agents' records.
///
/// It opens the profile's sealed credential as [`ProbeSecrets`] does, but hands out only a
/// redactor, which replaces values and never returns one: the public API's state can hold this
/// and secrets stay write-only there.
pub struct RecordScrubber {
    secrets: ProbeSecrets,
}

impl std::fmt::Debug for RecordScrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordScrubber").finish_non_exhaustive()
    }
}

impl RecordScrubber {
    pub fn new(profiles: Arc<dyn AuthProfileRepository>, cipher: Arc<dyn Cipher>) -> Self {
        Self {
            secrets: ProbeSecrets::new(profiles, cipher),
        }
    }

    /// The redactor of the profile's current credential; one with nothing to replace without
    /// a profile, or for a profile that is gone. A credential that does not open is an error:
    /// records are not shown when they cannot be scrubbed.
    pub async fn redactor(
        &self,
        tenant: TenantId,
        profile: Option<AuthProfileId>,
    ) -> Result<Redactor, AppError> {
        let Some(profile) = profile else {
            return Ok(Redactor::none());
        };
        Ok(self
            .secrets
            .credential(tenant, profile)
            .await?
            .map_or_else(Redactor::none, |credential| Redactor::of(&credential)))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use serde_json::json;
    use stonefly_domain::monitoring::StaticCredential;

    use super::*;

    fn secret(value: &str) -> SecretString {
        SecretString::from(value.to_owned())
    }

    fn redactor(query: &str, header: &str) -> Redactor {
        Redactor::of(&Credential::Static(
            StaticCredential::new(
                vec![("x-api-key".to_owned(), secret(header))],
                vec![("token".to_owned(), secret(query))],
                vec![("session".to_owned(), secret("cookie-value-1"))],
                Some(secret("bearer-token-1")),
            )
            .unwrap(),
        ))
    }

    #[test]
    fn every_value_is_replaced_as_sent_and_as_a_url_carries_it() {
        let redactor = redactor("a b+c/d", "header-value-1");
        let mut record = json!({
            "url": "https://cdn.example.com/live.m3u8?token=a%20b%2Bc%2Fd",
            "redirects": [{ "to": "https://edge.example.com/live.m3u8?token=a+b%2bc%2fd" }],
            "headers": [{ "name": "x-echo", "value": "HEADER-VALUE-1, cookie-value-1" }],
            "detail": "refused bearer-token-1 and a b+c/d",
        });
        redactor.scrub(&mut record);
        assert_eq!(
            record,
            json!({
                "url": "https://cdn.example.com/live.m3u8?token=REDACTED",
                "redirects": [{ "to": "https://edge.example.com/live.m3u8?token=REDACTED" }],
                "headers": [{ "name": "x-echo", "value": "REDACTED, REDACTED" }],
                "detail": "refused REDACTED and REDACTED",
            })
        );
    }

    #[test]
    fn a_value_inside_another_is_replaced_with_the_longer_one_whole() {
        let redactor = redactor("abcd", "abcdefgh");
        let mut record = json!(["xabcdefghx", "abcd"]);
        redactor.scrub(&mut record);
        assert_eq!(record, json!(["xREDACTEDx", "REDACTED"]));
    }

    #[test]
    fn structure_and_values_too_short_to_be_secrets_are_left_alone() {
        // A numeric value that a timestamp, a duration and an address happen to contain.
        let redactor = redactor("2027", "123");
        let mut record = json!({
            "started_at": "2027-01-15T08:00:00.2027Z",
            "elapsed": "PT2027S",
            "server_ip": "192.0.2.27",
            "status": 200,
            "url": "https://cdn.example.com/2027/live.m3u8?k=123",
        });
        redactor.scrub(&mut record);
        assert_eq!(record["started_at"], "2027-01-15T08:00:00.2027Z");
        assert_eq!(record["elapsed"], "PT2027S");
        assert_eq!(
            record["url"],
            "https://cdn.example.com/REDACTED/live.m3u8?k=123"
        );
        assert!(!format!("{redactor:?}").contains("2027"));
    }

    #[test]
    fn nothing_is_replaced_without_a_credential() {
        let mut record = json!({ "url": "https://cdn.example.com/live.m3u8" });
        let before = record.clone();
        assert!(Redactor::none().is_empty());
        Redactor::none().scrub(&mut record);
        assert_eq!(record, before);
    }
}
