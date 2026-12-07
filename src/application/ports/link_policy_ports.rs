//! Port for a tenant's public-link policy.
//!
//! The policy is the tenant's own setting, stored in
//! `storage.tenant_link_policies` (tenant-scoped, row-level security), so
//! every method here acts on the tenant the CALLING TASK runs for. Who may
//! change it is decided by `LinkPolicyService`, never by an implementation
//! of this port.
//!
//! Design: `docs/architecture/public-links-and-drops.md`.

use async_trait::async_trait;
use uuid::Uuid;

use crate::common::errors::DomainError;

/// Hard ceiling on `max_expiry_days`: ten years. A larger number is a typo.
pub const MAX_EXPIRY_DAYS_CEILING: u32 = 3650;

/// What a tenant allows its users to do with public links.
///
/// It combines with each drive's own policies (`DrivePolicies`): a link
/// must satisfy both, so the stricter of the two always wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkPolicy {
    /// Public links may be created, and existing ones resolve. Off: no
    /// link of the tenant opens, for anyone, including links made before
    /// it was switched off (they are kept, and work again if it is
    /// switched back on).
    pub links_enabled: bool,
    /// Upload-only links (drops). Meaningful only with `links_enabled`.
    pub drops_enabled: bool,
    /// Every new link must carry a password, and a password may not be
    /// removed from an existing one.
    pub require_password: bool,
    /// `None` = no cap. Otherwise a link must expire within this many days.
    pub max_expiry_days: Option<u32>,
}

impl LinkPolicy {
    /// The policy of a tenant that has never set one.
    ///
    /// THE default, in one place. Single-tenant installs keep what they
    /// had before this policy existed: everything allowed. In multi-tenant
    /// mode a new tenant starts with links and drops OFF until one of its
    /// administrators enables them (deny by default: an anonymous door
    /// into a tenant is the tenant's decision to open, not the platform's).
    pub fn default_for_mode(multi_tenant: bool) -> Self {
        Self {
            links_enabled: !multi_tenant,
            drops_enabled: !multi_tenant,
            require_password: false,
            max_expiry_days: None,
        }
    }

    /// Whether upload-only links are usable: both switches on.
    pub fn drops_usable(&self) -> bool {
        self.links_enabled && self.drops_enabled
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        if let Some(days) = self.max_expiry_days
            && (days == 0 || days > MAX_EXPIRY_DAYS_CEILING)
        {
            return Err(DomainError::validation_error(format!(
                "max_expiry_days must be between 1 and {MAX_EXPIRY_DAYS_CEILING}, or null for no cap"
            )));
        }
        Ok(())
    }
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait LinkPolicyPort: Send + Sync + 'static {
    /// The current tenant's stored policy; `None` if it never set one.
    async fn get(&self) -> Result<Option<LinkPolicy>, DomainError>;

    /// Store the current tenant's policy.
    async fn set(&self, policy: LinkPolicy, updated_by: Uuid) -> Result<(), DomainError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deny-by-default rule Coleman is asked to confirm: a tenant on a
    /// multi-tenant server has no public links until its administrator
    /// turns them on; a single-tenant install is unchanged.
    #[test]
    fn a_new_tenant_has_links_off_and_a_single_tenant_install_is_unchanged() {
        let mt = LinkPolicy::default_for_mode(true);
        assert!(!mt.links_enabled);
        assert!(!mt.drops_enabled);
        assert!(!mt.drops_usable());

        let st = LinkPolicy::default_for_mode(false);
        assert!(st.links_enabled && st.drops_enabled);
        assert!(!st.require_password);
        assert_eq!(st.max_expiry_days, None);
    }

    #[test]
    fn drops_need_links() {
        let p = LinkPolicy {
            links_enabled: false,
            drops_enabled: true,
            require_password: false,
            max_expiry_days: None,
        };
        assert!(!p.drops_usable());
    }

    #[test]
    fn the_expiry_cap_is_bounded() {
        let mut p = LinkPolicy::default_for_mode(false);
        p.max_expiry_days = Some(0);
        assert!(p.validate().is_err());
        p.max_expiry_days = Some(MAX_EXPIRY_DAYS_CEILING + 1);
        assert!(p.validate().is_err());
        p.max_expiry_days = Some(30);
        assert!(p.validate().is_ok());
        p.max_expiry_days = None;
        assert!(p.validate().is_ok());
    }
}
