use std::fmt;

use jiff::Timestamp;
use uuid::Uuid;

use crate::ValidationError;

/// Identifies a tenant. Every stored row carries one, so the service can host more than one
/// organisation later without a schema rewrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantId(Uuid);

impl TenantId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// URL-safe tenant handle: 2 to 63 characters of `a-z`, `0-9` and `-`, starting with a
/// letter or digit.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TenantSlug(String);

impl TenantSlug {
    pub const MIN_LEN: usize = 2;
    pub const MAX_LEN: usize = 63;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let slug = raw.trim();
        let len = slug.chars().count();
        if !(Self::MIN_LEN..=Self::MAX_LEN).contains(&len) {
            return Err(ValidationError::new(
                "tenant_slug",
                format!(
                    "must be {} to {} characters long",
                    Self::MIN_LEN,
                    Self::MAX_LEN
                ),
            ));
        }
        let mut chars = slug.chars();
        let starts_well = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !starts_well || !rest_ok {
            return Err(ValidationError::new(
                "tenant_slug",
                "may contain only a-z, 0-9 and '-', and must start with a letter or digit",
            ));
        }
        Ok(Self(slug.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TenantSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Human-readable tenant name, 1 to 200 characters after trimming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantName(String);

impl TenantName {
    pub const MAX_LEN: usize = 200;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let name = raw.trim();
        if name.is_empty() || name.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "tenant_name",
                format!("must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        Ok(Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    id: TenantId,
    slug: TenantSlug,
    name: TenantName,
    created_at: Timestamp,
}

impl Tenant {
    pub fn new(id: TenantId, slug: TenantSlug, name: TenantName, created_at: Timestamp) -> Self {
        Self {
            id,
            slug,
            name,
            created_at,
        }
    }

    pub fn id(&self) -> TenantId {
        self.id
    }

    pub fn slug(&self) -> &TenantSlug {
        &self.slug
    }

    pub fn name(&self) -> &TenantName {
        &self.name
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_accepts_lowercase_digits_and_dashes() {
        let slug = TenantSlug::parse("  noc-team-1 ").unwrap();
        assert_eq!(slug.as_str(), "noc-team-1");
    }

    #[test]
    fn slug_rejects_bad_values() {
        for bad in [
            "",
            "a",
            "-leading",
            "Upper",
            "has space",
            "under_score",
            &"x".repeat(64),
        ] {
            assert!(TenantSlug::parse(bad).is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn tenant_name_is_trimmed_and_bounded() {
        assert_eq!(TenantName::parse("  NOC  ").unwrap().as_str(), "NOC");
        assert!(TenantName::parse("   ").is_err());
        assert!(TenantName::parse(&"n".repeat(201)).is_err());
    }
}
