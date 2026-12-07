//! Port for a tenant's storage quota and what the tenant stores against it.
//!
//! The quota lives on `auth.tenants`; the running counters on
//! `storage.tenant_usage`, which is tenant-scoped like every other storage
//! table. So every method here acts on the tenant the CALLING TASK runs
//! for: a caller that acts on another tenant (the platform operator) wraps
//! the call in `tenant_context::scope`. Who may call is decided by
//! `TenantQuotaService`, never by an implementation of this port.
//!
//! Design: `docs/architecture/storage-quotas.md` § Tenant quota.

use async_trait::async_trait;

use crate::common::errors::DomainError;
use crate::domain::entities::tenant::TenantId;

/// What a tenant stores, measured the way its quota is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantStorage {
    pub tenant: TenantId,
    /// `None` = unlimited.
    pub quota_bytes: Option<i64>,
    /// Every file (trashed included) plus every version.
    pub used_bytes: i64,
    /// The versions' share of `used_bytes`.
    pub version_bytes: i64,
}

impl TenantStorage {
    /// What the upload gate counts: current content, without history.
    /// History only ever occupies free space, so it is not counted
    /// against a new write (it is pruned to make room instead).
    pub fn current_bytes(&self) -> i64 {
        (self.used_bytes - self.version_bytes).max(0)
    }

    /// What can still be written before the gate refuses. `None` when
    /// unlimited.
    pub fn available_bytes(&self) -> Option<i64> {
        self.quota_bytes.map(|q| (q - self.current_bytes()).max(0))
    }
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TenantQuotaPort: Send + Sync + 'static {
    /// Set (`Some`, > 0) or lift (`None`) the quota of `tenant`, and
    /// create, recompute or drop its counters to match — one transaction.
    /// Must run in `tenant`'s scope.
    async fn set_quota(
        &self,
        tenant: TenantId,
        quota_bytes: Option<i64>,
    ) -> Result<(), DomainError>;

    /// The tenant's quota and usage. Without a quota there are no cached
    /// counters, so the usage is computed from the drives and versions
    /// (an admin read, not a hot path). Must run in `tenant`'s scope.
    async fn storage(&self, tenant: TenantId) -> Result<TenantStorage, DomainError>;

    /// Delete the tenant's oldest versions while it stores more than its
    /// quota. Returns the bytes pruned (0 when it fits, or has no quota).
    /// Must run in `tenant`'s scope.
    async fn prune(&self, tenant: TenantId) -> Result<i64, DomainError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::tenant::DEFAULT_TENANT_ID;

    fn usage(quota: Option<i64>, used: i64, versions: i64) -> TenantStorage {
        TenantStorage {
            tenant: DEFAULT_TENANT_ID,
            quota_bytes: quota,
            used_bytes: used,
            version_bytes: versions,
        }
    }

    /// History is not current content: a tenant full of versions still
    /// has room, because the versions give way to the next write.
    #[test]
    fn available_space_does_not_count_history() {
        let u = usage(Some(100), 90, 60);
        assert_eq!(u.current_bytes(), 30);
        assert_eq!(u.available_bytes(), Some(70));
    }

    #[test]
    fn unlimited_has_no_available_figure_and_overfull_is_zero() {
        assert_eq!(usage(None, 90, 60).available_bytes(), None);
        assert_eq!(usage(Some(10), 50, 0).available_bytes(), Some(0));
        // A counter drifted below its versions share never goes negative.
        assert_eq!(usage(Some(10), 5, 8).current_bytes(), 0);
    }
}
