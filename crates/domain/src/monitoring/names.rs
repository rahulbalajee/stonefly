//! Human names for channels, endpoints, auth profiles and probe profiles.
//!
//! Every value type in this module tree has two ways in: `parse`, which applies today's rules
//! to input, and `restore`, which trusts what a repository stored because it passed `parse`
//! when it was written. Reads use `restore`, so a rule tightened later never turns rows written
//! before it into errors (CONTRIBUTING, "Database").

use crate::ValidationError;

fn parse_name(raw: &str, max: usize) -> Result<String, ValidationError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > max {
        return Err(ValidationError::new(
            "name",
            format!("must be 1 to {max} characters long"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(ValidationError::new(
            "name",
            "must not contain control characters such as tabs or line breaks",
        ));
    }
    Ok(name.to_owned())
}

/// A channel's name, 1 to 200 characters after trimming. Unique among a tenant's channels,
/// ignoring case, so an operator never has to tell two "Sports 1" apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChannelName(String);

impl ChannelName {
    pub const MAX_LEN: usize = 200;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An endpoint's name within its channel ("primary", "cdn-b"), 1 to 100 characters. Unique
/// within the channel, ignoring case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EndpointName(String);

impl EndpointName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An auth profile's name, 1 to 100 characters. Unique among a tenant's profiles, ignoring case.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AuthProfileName(String);

impl AuthProfileName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A probe profile's name, 1 to 100 characters. Unique among a tenant's live profiles and the
/// built-ins, ignoring case, since a tenant chooses from both in one list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProbeProfileName(String);

impl ProbeProfileName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        parse_name(raw, Self::MAX_LEN).map(Self)
    }

    /// A stored name, trusted as it passed [`Self::parse`] when it was written. Only
    /// repositories call this.
    pub fn restore(stored: String) -> Self {
        Self(stored)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
