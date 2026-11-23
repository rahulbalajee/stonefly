use std::fmt;

use jiff::Timestamp;
use uuid::Uuid;

use super::{Role, TenantId};
use crate::ValidationError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UserId(Uuid);

impl UserId {
    pub const fn from_uuid(id: Uuid) -> Self {
        Self(id)
    }

    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An email address, trimmed and lowercased.
///
/// The check is deliberately shallow (one `@`, non-empty parts, no whitespace, at most 254
/// characters). Identity providers own real address validation; this type only stops values
/// that cannot be an address at all.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Email(String);

impl Email {
    pub const MAX_LEN: usize = 254;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let email = raw.trim().to_lowercase();
        let invalid = |reason: &str| Err(ValidationError::new("email", reason));
        if email.is_empty() || email.chars().count() > Self::MAX_LEN {
            return invalid("must be 1 to 254 characters long");
        }
        if email.chars().any(char::is_whitespace) {
            return invalid("must not contain whitespace");
        }
        match email.split_once('@') {
            Some((local, domain))
                if !local.is_empty() && !domain.is_empty() && !domain.contains('@') =>
            {
                Ok(Self(email))
            }
            Some(_) | None => invalid("must look like name@domain"),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Email {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The name shown for a user, 1 to 100 characters after trimming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayName(String);

impl DisplayName {
    pub const MAX_LEN: usize = 100;

    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let name = raw.trim();
        if name.is_empty() || name.chars().count() > Self::MAX_LEN {
            return Err(ValidationError::new(
                "display_name",
                format!("must be 1 to {} characters long", Self::MAX_LEN),
            ));
        }
        Ok(Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Everything needed to create a user. Ids and timestamps come from the caller so the domain
/// stays deterministic.
#[derive(Debug, Clone)]
pub struct NewUser {
    pub id: UserId,
    pub tenant_id: TenantId,
    pub email: Email,
    pub display_name: DisplayName,
    pub role: Role,
    pub now: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    id: UserId,
    tenant_id: TenantId,
    email: Email,
    display_name: DisplayName,
    role: Role,
    created_at: Timestamp,
    updated_at: Timestamp,
    version: i64,
}

impl User {
    /// A user that has not been stored yet.
    pub fn new(new: NewUser) -> Self {
        Self {
            id: new.id,
            tenant_id: new.tenant_id,
            email: new.email,
            display_name: new.display_name,
            role: new.role,
            created_at: new.now,
            updated_at: new.now,
            version: 1,
        }
    }

    /// Rebuilds a stored user. Only repositories call this.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the stored columns one to one"
    )]
    pub fn restore(
        id: UserId,
        tenant_id: TenantId,
        email: Email,
        display_name: DisplayName,
        role: Role,
        created_at: Timestamp,
        updated_at: Timestamp,
        version: i64,
    ) -> Self {
        Self {
            id,
            tenant_id,
            email,
            display_name,
            role,
            created_at,
            updated_at,
            version,
        }
    }

    pub fn id(&self) -> UserId {
        self.id
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn email(&self) -> &Email {
        &self.email
    }

    pub fn display_name(&self) -> &DisplayName {
        &self.display_name
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn created_at(&self) -> Timestamp {
        self.created_at
    }

    pub fn updated_at(&self) -> Timestamp {
        self.updated_at
    }

    /// Optimistic concurrency version, incremented on every stored change.
    pub fn version(&self) -> i64 {
        self.version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_is_trimmed_and_lowercased() {
        let email = Email::parse("  Ops.Team@Example.COM ").unwrap();
        assert_eq!(email.as_str(), "ops.team@example.com");
    }

    #[test]
    fn email_rejects_values_that_cannot_be_addresses() {
        for bad in [
            "",
            "plain",
            "@example.com",
            "ops@",
            "a@b@c",
            "ops @example.com",
        ] {
            assert!(Email::parse(bad).is_err(), "accepted {bad:?}");
        }
        let too_long = format!("{}@example.com", "a".repeat(250));
        assert!(Email::parse(&too_long).is_err());
    }

    #[test]
    fn display_name_is_trimmed_and_bounded() {
        assert_eq!(DisplayName::parse(" Rahul ").unwrap().as_str(), "Rahul");
        assert!(DisplayName::parse("").is_err());
        assert!(DisplayName::parse(&"n".repeat(101)).is_err());
    }

    #[test]
    fn new_user_starts_at_version_one_with_equal_timestamps() {
        let now = Timestamp::constant(1_800_000_000, 0);
        let user = User::new(NewUser {
            id: UserId::from_uuid(Uuid::from_u128(1)),
            tenant_id: TenantId::from_uuid(Uuid::from_u128(2)),
            email: Email::parse("ops@example.com").unwrap(),
            display_name: DisplayName::parse("Ops").unwrap(),
            role: Role::Operator,
            now,
        });
        assert_eq!(user.version(), 1);
        assert_eq!(user.created_at(), user.updated_at());
    }
}
