//! DTO for a tenant's public-link policy:
//! `GET/PUT /api/admin/tenant/link-policy`.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::application::ports::link_policy_ports::LinkPolicy;

/// What a tenant allows its users to do with public links. Read and
/// written whole: a `PUT` replaces every field.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LinkPolicyDto {
    /// Public links may be created and existing ones open. `false` closes
    /// every link of the tenant at once; they are kept, not deleted.
    pub links_enabled: bool,
    /// Upload-only links (drops). Has effect only with `links_enabled`.
    pub drops_enabled: bool,
    /// Every new link needs a password, and one cannot be removed.
    pub require_password: bool,
    /// A link must expire within this many days. `null` = no cap.
    #[serde(default)]
    pub max_expiry_days: Option<u32>,
}

impl From<LinkPolicy> for LinkPolicyDto {
    fn from(p: LinkPolicy) -> Self {
        Self {
            links_enabled: p.links_enabled,
            drops_enabled: p.drops_enabled,
            require_password: p.require_password,
            max_expiry_days: p.max_expiry_days,
        }
    }
}

impl From<LinkPolicyDto> for LinkPolicy {
    fn from(p: LinkPolicyDto) -> Self {
        Self {
            links_enabled: p.links_enabled,
            drops_enabled: p.drops_enabled,
            require_password: p.require_password,
            max_expiry_days: p.max_expiry_days,
        }
    }
}
