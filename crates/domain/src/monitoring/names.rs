//! Human names for channels, endpoints and auth profiles.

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

    pub fn as_str(&self) -> &str {
        &self.0
    }
}
