//! Tenant — the isolation boundary of a multi-tenant deployment.
//!
//! See `docs/architecture/multi-tenancy.md`. A tenant is identified by an
//! immutable UUID; its slug and hostnames are labels that can change.

use std::fmt;

use uuid::Uuid;

/// The tenant every pre-multi-tenant row belongs to, and the only tenant
/// of a server running in single-tenant mode. Fixed by the migration
/// `20261206000000_tenants.sql`, which also hard-codes it in
/// `auth.current_tenant_id()`.
pub const DEFAULT_TENANT_ID: TenantId =
    TenantId(Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001));

/// An immutable tenant identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantId(pub Uuid);

impl TenantId {
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }

    pub fn is_default(&self) -> bool {
        *self == DEFAULT_TENANT_ID
    }
}

impl fmt::Display for TenantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Lifecycle state. Only `Active` tenants serve requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantState {
    Active,
    Suspended,
}

impl TenantState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TenantState::Active => "active",
            TenantState::Suspended => "suspended",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(TenantState::Active),
            "suspended" => Some(TenantState::Suspended),
            _ => None,
        }
    }
}

/// A registered tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    pub id: TenantId,
    pub slug: String,
    pub display_name: String,
    pub state: TenantState,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Rust constant and the SQL constant must be the same tenant, or
    /// every existing row would belong to a tenant the server never routes to.
    #[test]
    fn default_tenant_matches_the_migration_constant() {
        assert_eq!(
            DEFAULT_TENANT_ID.to_string(),
            "00000000-0000-4000-8000-000000000001"
        );
        let sql = include_str!("../../../migrations/20261206000000_tenants.sql");
        assert!(sql.contains("'00000000-0000-4000-8000-000000000001'::uuid"));
    }

    #[test]
    fn state_round_trips() {
        for s in [TenantState::Active, TenantState::Suspended] {
            assert_eq!(TenantState::parse(s.as_str()), Some(s));
        }
        assert_eq!(TenantState::parse("deleted"), None);
    }
}
