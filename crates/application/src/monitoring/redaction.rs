//! Scrubbing an endpoint's secret values out of what its agents reported: at ingestion, before
//! it is stored ([`IngestScrubber`], ADR 0015), and again before a public read returns it
//! ([`RecordScrubber`]).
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

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};

use jiff::{SignedDuration, Timestamp};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use stonefly_domain::identity::TenantId;
use stonefly_domain::monitoring::{AuthProfileId, Credential, EndpointId};

use super::ProbeSecrets;
use crate::AppError;
use crate::ports::{AuthProfileRepository, Cipher, Clock};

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
        Self::from_needles(needles)
    }

    /// Longest first, so a value that contains another is replaced whole.
    fn from_needles(mut needles: Vec<String>) -> Self {
        needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        needles.dedup();
        Self {
            needles: needles.into_iter().map(SecretString::from).collect(),
        }
    }

    /// One redactor that finds the values of all of them: an endpoint's credential and those it
    /// moved off, while records made with them may still arrive. One redactor rather than each
    /// in turn, so a value that contains another's is still replaced whole.
    pub fn union(redactors: &[Arc<Self>]) -> Self {
        Self::from_needles(
            redactors
                .iter()
                .flat_map(|redactor| &redactor.needles)
                .map(|needle| needle.expose_secret().to_owned())
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    /// Replaces every secret value in `text`, as [`Self::scrub`] does in each string of a record:
    /// for the free text ingestion judges by and keeps in an endpoint's reason and memory (a
    /// failure's detail, a playlist warning).
    pub fn scrub_string(&self, text: &mut String) {
        if self.needles.is_empty() {
            return;
        }
        if let Some(scrubbed) = self.scrub_text(text) {
            *text = scrubbed;
        }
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
    text.parse::<Timestamp>().is_ok()
        || text.parse::<SignedDuration>().is_ok()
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

/// What a record keeps when its endpoint's credential cannot be opened, so its secret values
/// cannot be looked for: everything but the parts that can carry one. The request record (the
/// URL asked for, the response headers kept, every redirect's target) becomes null, and every
/// failure's `detail` and playlist warning's `message` becomes empty. Times, durations,
/// counts, statuses, rendition keys (which never hold a credential) and failure kinds stay, so
/// the record still reads as what it is.
///
/// Dropping is the rule, not looking for anything URL-like: a credential's values travel in
/// header values, cookies and bearer tokens no URL pattern matches, and what such a pattern can
/// find the agent's own redaction has already replaced.
pub fn withhold_record(record: &mut Value) {
    match record {
        Value::Object(fields) => {
            for (name, value) in fields.iter_mut() {
                match (name.as_str(), &mut *value) {
                    ("request", _) => *value = Value::Null,
                    ("detail" | "message", Value::String(text)) => text.clear(),
                    _ => withhold_record(value),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                withhold_record(item);
            }
        }
        Value::String(_) | Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// How one report is made safe to store.
#[derive(Debug, Clone)]
pub enum Scrub {
    /// Every value of the endpoint's credential is replaced (nothing, without one).
    Redact(Arc<Redactor>),
    /// The credential could not be opened: what could carry a value is dropped
    /// ([`withhold_record`]), never stored as it came.
    Withhold,
}

impl Scrub {
    /// For an endpoint without an auth profile: nothing to look for.
    pub fn nothing() -> Self {
        Self::Redact(Arc::new(Redactor::none()))
    }

    /// Makes a stored record safe.
    pub fn record(&self, record: &mut Value) {
        match self {
            Self::Redact(redactor) => redactor.scrub(record),
            Self::Withhold => withhold_record(record),
        }
    }

    /// Makes free text safe: scrubbed, or emptied when it cannot be.
    pub fn text(&self, text: &mut String) {
        match self {
            Self::Redact(redactor) => redactor.scrub_string(text),
            Self::Withhold => text.clear(),
        }
    }

    /// Whether there is anything to do.
    pub fn is_noop(&self) -> bool {
        matches!(self, Self::Redact(redactor) if redactor.is_empty())
    }
}

/// How long an endpoint's previous credential is still looked for once the endpoint moved off
/// it (the credential replaced, or the endpoint given another auth profile or none): a little
/// over the ingestion window's 5 minutes, past which no observation made with it is stored.
/// Neither change moves the assignment's generation (ADR 0015), so the reports a session made
/// with the old credential are still accepted meanwhile.
pub const RETIRED_CREDENTIAL_KEPT: SignedDuration = SignedDuration::from_secs(6 * 60);

/// How long a credential that did not open is left before ingestion tries it again: its
/// endpoint's records are withheld meanwhile, and a key source that is down is not asked
/// again on every batch.
pub const UNOPENED_CREDENTIAL_RETRY: SignedDuration = SignedDuration::from_secs(30);

/// More opened credentials than this, and the cache starts afresh, as a new process would:
/// profiles are a few dozen, so only replaced generations could pile up.
const MAX_CACHED_CREDENTIALS: usize = 4_096;

/// More endpoints remembered than this, and they are forgotten, as by a new process: all that
/// is lost is which credential each used before, looked for in the window after a move.
const MAX_REMEMBERED_ENDPOINTS: usize = 65_536;

/// Finds the endpoints' secret values in what their agents report, before ingestion stores it
/// (ADR 0015): the server's line after the agent's own redaction, so what the database holds is
/// already clean; the public reads scrub again ([`RecordScrubber`]).
///
/// Opening a credential costs a database read and an AES-GCM open, too much for every report
/// (each endpoint reports about twice a second). So each one opened is kept, keyed by tenant,
/// auth profile and the generation of its sealed secret. Ingestion looks up, once per batch,
/// which profile each endpoint uses and that generation: a credential replaced gives a new key,
/// opened at that batch; anything else is served from here. The key cached is the generation
/// actually opened, which is newer than the one looked up when the credential was replaced in
/// between: the next batch reads that generation and finds it.
///
/// An endpoint that moved off a credential (replaced, or another profile, or none) still has
/// its values looked for, with the current one's, for [`RETIRED_CREDENTIAL_KEPT`] after this
/// process first saw the move, since its session may still report what it made with the old
/// one. Only values this process opened can be looked for: a process started after the move
/// never knew the old ones. A credential that does not open is tried again after
/// [`UNOPENED_CREDENTIAL_RETRY`]; meanwhile, and while the endpoint moved off one that never
/// opened, its records are withheld.
pub struct IngestScrubber {
    secrets: Arc<ProbeSecrets>,
    clock: Arc<dyn Clock>,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for IngestScrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestScrubber").finish_non_exhaustive()
    }
}

/// One auth profile's credential as sealed at one generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CredentialKey {
    tenant: TenantId,
    profile: AuthProfileId,
    generation: i64,
}

#[derive(Default)]
struct Cache {
    /// Every credential this process opened, or failed to, by generation. A replaced one stays:
    /// the database no longer holds its values, and late reports may quote them.
    opened: HashMap<CredentialKey, Opened>,
    /// The credential each endpoint was last scrubbed with, and those it moved off recently.
    endpoints: HashMap<(TenantId, EndpointId), Seen>,
}

enum Opened {
    Ready(Arc<Redactor>),
    Failed { retry_at: Timestamp },
}

struct Seen {
    current: Option<CredentialKey>,
    /// Each credential the endpoint moved off, looked for until its time.
    retired: Vec<(CredentialKey, Timestamp)>,
}

impl IngestScrubber {
    pub fn new(secrets: Arc<ProbeSecrets>, clock: Arc<dyn Clock>) -> Self {
        Self {
            secrets,
            clock,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// How to scrub the reports of `endpoint`, whose auth profile and its sealed secret's
    /// generation are `credential` (`None` without a profile). Never fails: a credential that
    /// cannot be opened is [`Scrub::Withhold`].
    pub async fn scrub(
        &self,
        tenant: TenantId,
        endpoint: EndpointId,
        credential: Option<(AuthProfileId, i64)>,
    ) -> Scrub {
        let now = self.clock.now();
        let current = match credential {
            Some((profile, generation)) => {
                let key = CredentialKey {
                    tenant,
                    profile,
                    generation,
                };
                self.open(key, now).await
            }
            None => None,
        };
        lock(&self.cache).scrub_for((tenant, endpoint), current, now)
    }

    /// The key `key`'s credential is cached under, opened unless the cache holds it (or a
    /// failure to open it that is not yet due for a retry); `None` when the profile was deleted
    /// since the lookup, its credential erased.
    async fn open(&self, key: CredentialKey, now: Timestamp) -> Option<CredentialKey> {
        if lock(&self.cache).holds(key, now) {
            return Some(key);
        }
        let opened = self
            .secrets
            .credential_and_generation(key.tenant, key.profile)
            .await;
        let mut cache = lock(&self.cache);
        if cache.opened.len() >= MAX_CACHED_CREDENTIALS {
            // The endpoints go too: the credentials they moved off would be forgotten anyway.
            *cache = Cache::default();
        }
        match opened {
            Ok(Some((credential, generation))) => {
                let opened = CredentialKey { generation, ..key };
                cache
                    .opened
                    .insert(opened, Opened::Ready(Arc::new(Redactor::of(&credential))));
                Some(opened)
            }
            Ok(None) => None,
            Err(_) => {
                let retry_at = now.checked_add(UNOPENED_CREDENTIAL_RETRY).unwrap_or(now);
                cache.opened.insert(key, Opened::Failed { retry_at });
                Some(key)
            }
        }
    }
}

impl Cache {
    /// Whether `key` need not be opened now.
    fn holds(&self, key: CredentialKey, now: Timestamp) -> bool {
        match self.opened.get(&key) {
            Some(Opened::Ready(_)) => true,
            Some(Opened::Failed { retry_at }) => now < *retry_at,
            None => false,
        }
    }

    /// Records `current` as the endpoint's credential, the one it had before as retired when
    /// they differ, and answers how to scrub its reports.
    fn scrub_for(
        &mut self,
        endpoint: (TenantId, EndpointId),
        current: Option<CredentialKey>,
        now: Timestamp,
    ) -> Scrub {
        let mut retired = Vec::new();
        if let Some(seen) = self.endpoints.remove(&endpoint) {
            retired = seen.retired;
            if let Some(before) = seen.current.filter(|before| Some(*before) != current) {
                retired.retain(|(key, _)| *key != before);
                let until = now.checked_add(RETIRED_CREDENTIAL_KEPT).unwrap_or(now);
                retired.push((before, until));
            }
            retired.retain(|(key, until)| now < *until && Some(*key) != current);
        }
        let scrub = self.compose(current, &retired);
        if current.is_some() || !retired.is_empty() {
            if self.endpoints.len() >= MAX_REMEMBERED_ENDPOINTS {
                self.endpoints.clear();
            }
            self.endpoints.insert(endpoint, Seen { current, retired });
        }
        scrub
    }

    /// One scrub that looks for the values of the current credential and of the retired ones,
    /// or withholds when one of them never opened: its values cannot be looked for. One that
    /// the cache forgot is skipped, as a new process never knew it. After a move, the union is
    /// built for every batch until the retired ones expire: microseconds, against a report's
    /// milliseconds of database time.
    fn compose(
        &self,
        current: Option<CredentialKey>,
        retired: &[(CredentialKey, Timestamp)],
    ) -> Scrub {
        let mut redactors = Vec::with_capacity(1 + retired.len());
        for key in current.iter().chain(retired.iter().map(|(key, _)| key)) {
            match self.opened.get(key) {
                Some(Opened::Ready(redactor)) => redactors.push(redactor.clone()),
                Some(Opened::Failed { .. }) => return Scrub::Withhold,
                None => {}
            }
        }
        match redactors.as_slice() {
            [] => Scrub::nothing(),
            [only] => Scrub::Redact(only.clone()),
            several => Scrub::Redact(Arc::new(Redactor::union(several))),
        }
    }
}

/// The cache stays usable after a panic elsewhere: it holds no invariant a half-done update
/// could break.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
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
