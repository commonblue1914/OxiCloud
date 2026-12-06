//! DTOs for the tenant storage quota: `PUT/GET /api/platform/tenants/{id}/quota|storage`
//! for the platform operator, `GET /api/admin/tenant/storage` for a tenant's
//! own administrators.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::application::ports::tenant_quota_ports::TenantStorage;

/// Set or lift a tenant's storage quota.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetTenantQuotaDto {
    /// Bytes the tenant may store, files plus versions. `null` or `0`
    /// lifts the quota (unlimited); a negative number is refused.
    pub quota_bytes: Option<i64>,
}

/// What a tenant stores against its quota.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TenantStorageDto {
    pub tenant_id: String,
    /// `null` = unlimited.
    pub quota_bytes: Option<i64>,
    /// Every file (trashed included) plus every version.
    pub used_bytes: i64,
    /// The versions' share of `used_bytes`. Versions only occupy free
    /// space: the oldest are pruned to make room for new content.
    pub version_bytes: i64,
    /// `used_bytes - version_bytes` — what new uploads are checked against.
    pub current_bytes: i64,
    /// What can still be uploaded before the quota refuses. `null` when
    /// unlimited.
    pub available_bytes: Option<i64>,
}

impl From<TenantStorage> for TenantStorageDto {
    fn from(s: TenantStorage) -> Self {
        Self {
            tenant_id: s.tenant.to_string(),
            quota_bytes: s.quota_bytes,
            used_bytes: s.used_bytes,
            version_bytes: s.version_bytes,
            current_bytes: s.current_bytes(),
            available_bytes: s.available_bytes(),
        }
    }
}
