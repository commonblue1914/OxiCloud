//! DTOs for the platform tenant-management API (`/api/platform/tenants`).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::application::dtos::user_dto::PublicUserDto;
use crate::application::ports::tenant_ports::TenantRecord;

/// A tenant as the platform operator sees it.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TenantDto {
    pub id: String,
    pub slug: String,
    pub display_name: String,
    /// `active` or `suspended`.
    pub state: String,
    /// Hostnames that route to this tenant, lowercase, without port.
    pub hostnames: Vec<String>,
}

impl From<TenantRecord> for TenantDto {
    fn from(r: TenantRecord) -> Self {
        Self {
            id: r.tenant.id.to_string(),
            slug: r.tenant.slug,
            display_name: r.tenant.display_name,
            state: r.tenant.state.as_str().to_string(),
            hostnames: r.hostnames,
        }
    }
}

/// Create a tenant and its first owner.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTenantDto {
    pub slug: String,
    pub display_name: String,
    pub hostnames: Vec<String>,
    pub owner_username: String,
    pub owner_email: String,
    /// Initial password of the tenant's owner.
    pub owner_password: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CreateTenantResponseDto {
    pub tenant: TenantDto,
    pub owner: PublicUserDto,
}
