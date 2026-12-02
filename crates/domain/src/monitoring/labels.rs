//! Labels and label selectors.
//!
//! Labels replace a fixed Product, Stream type and Channel hierarchy: customer, account, job id,
//! CDN, environment and tier are labels an operator filters and (later) alerts on. A selector
//! is a comma-separated list of `key=value` terms that must all match, the form list endpoints
//! accept (`customer=Example Sports,tier=premium`).

use std::collections::BTreeMap;

use crate::ValidationError;

const FIELD: &str = "labels";

fn is_alphanumeric(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// A label key: 1 to 63 characters of lowercase `a-z`, `0-9`, `.`, `_`, `-` and `/`, starting
/// and ending with a letter or digit (`tier`, `example.com/job-id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LabelKey(String);

impl LabelKey {
    pub const MAX_LEN: usize = 63;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let key = raw.trim();
        let len = key.chars().count();
        if len == 0 || len > Self::MAX_LEN {
            return Err(ValidationError::new(
                FIELD,
                format!("label key must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        if !key
            .chars()
            .all(|c| is_alphanumeric(c) || matches!(c, '.' | '_' | '-' | '/'))
        {
            return Err(ValidationError::new(
                FIELD,
                format!(
                    "label key {key:?} may contain only lowercase a-z, 0-9, '.', '_', '-' and '/'"
                ),
            ));
        }
        if !(key.starts_with(is_alphanumeric) && key.ends_with(is_alphanumeric)) {
            return Err(ValidationError::new(
                FIELD,
                format!("label key {key:?} must start and end with a letter or digit"),
            ));
        }
        Ok(Self(key.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A label value: up to 128 characters after trimming, free text (customer names have spaces
/// and capitals) except control characters and the selector separators `,` and `=`. May be
/// empty, for labels used as flags.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LabelValue(String);

impl LabelValue {
    pub const MAX_LEN: usize = 128;

    /// `key` only words the error. The value itself is never echoed: it is the operator's own
    /// text, but a long one makes an unreadable message.
    fn parse_for(key: &LabelKey, raw: &str) -> Result<Self, ValidationError> {
        let value = raw.trim();
        let key = key.as_str();
        if value.chars().any(char::is_control) {
            return Err(ValidationError::new(
                FIELD,
                format!("label {key}: values must not contain control characters"),
            ));
        }
        if value.contains([',', '=']) {
            return Err(ValidationError::new(
                FIELD,
                format!(
                    "label {key}: values must not contain ',' or '=', which separate selector terms"
                ),
            ));
        }
        if value.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                FIELD,
                format!(
                    "label {key}: values must be at most {} characters long",
                    Self::MAX_LEN
                ),
            ));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The labels of one channel or endpoint, at most [`Labels::MAX`], ordered by key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Labels(BTreeMap<LabelKey, LabelValue>);

impl Labels {
    pub const MAX: usize = 32;

    pub fn parse<I>(pairs: I) -> Result<Self, ValidationError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let pairs: Vec<_> = pairs.into_iter().collect();
        if pairs.len() > Self::MAX {
            return Err(ValidationError::new(
                FIELD,
                format!("at most {} labels are allowed", Self::MAX),
            ));
        }
        let mut labels = BTreeMap::new();
        for (raw_key, raw_value) in pairs {
            let key = LabelKey::parse(&raw_key)?;
            let value = LabelValue::parse_for(&key, &raw_value)?;
            if labels.contains_key(&key) {
                return Err(ValidationError::new(
                    FIELD,
                    format!("label key {:?} appears more than once", key.as_str()),
                ));
            }
            labels.insert(key, value);
        }
        Ok(Self(labels))
    }

    /// Stored labels, trusted as they passed [`Self::parse`] when they were written. Only
    /// repositories call this.
    pub fn restore<I>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        Self(
            pairs
                .into_iter()
                .map(|(key, value)| (LabelKey(key), LabelValue(value)))
                .collect(),
        )
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether every term of the selector names a label of this set with that exact value.
    pub fn matches(&self, selector: &LabelSelector) -> bool {
        selector
            .0
            .iter()
            .all(|(key, value)| self.0.get(key) == Some(value))
    }
}

/// `key=value` terms that must all match. An empty selector matches everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelSelector(BTreeMap<LabelKey, LabelValue>);

impl LabelSelector {
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let raw = raw.trim();
        let mut terms = BTreeMap::new();
        if raw.is_empty() {
            return Ok(Self(terms));
        }
        for term in raw.split(',') {
            let term = term.trim();
            if term.is_empty() {
                return Err(ValidationError::new(
                    FIELD,
                    "selector has an empty term; separate key=value terms with single commas",
                ));
            }
            let Some((raw_key, raw_value)) = term.split_once('=') else {
                return Err(ValidationError::new(
                    FIELD,
                    "every selector term must be key=value, for example tier=premium",
                ));
            };
            let key = LabelKey::parse(raw_key)?;
            let value = LabelValue::parse_for(&key, raw_value)?;
            if terms.contains_key(&key) {
                return Err(ValidationError::new(
                    FIELD,
                    format!(
                        "label {:?} appears more than once in the selector",
                        key.as_str()
                    ),
                ));
            }
            terms.insert(key, value);
        }
        Ok(Self(terms))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A stored selector, trusted as it passed the rules of [`Labels::parse`] when it was
    /// written. Only repositories call this.
    pub fn restore<I>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        Self(Labels::restore(pairs).0)
    }

    /// The terms, ordered by key.
    pub fn terms(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// A selector of exactly these labels: what a JSON body sends as an object of keys to values,
/// checked by the rules labels follow.
impl From<Labels> for LabelSelector {
    fn from(labels: Labels) -> Self {
        Self(labels.0)
    }
}
