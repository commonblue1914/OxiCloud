//! A tenant's public-link policy: whether links and drops are allowed at
//! all, whether a password is mandatory, and how long a link may live.
//!
//! **Who may call this.** Reading and setting the policy is any
//! administrator of the tenant (`AdminCallerPort::require_admin_caller`,
//! the same gate as the tenant's other admin endpoints; the `/api/admin`
//! nest declares the role and scope). [`Self::effective`] has no caller:
//! it is what `ShareService`, `ShareDropService` and the visitor
//! credential check read to enforce the policy.
//!
//! **Enforcement is not optional reading.** The policy is consulted
//! * when a link is created or changed (`ShareService`),
//! * every time a link token is opened, a password is checked or a file
//!   is dropped, and
//! * every time a visitor credential (the share ring) is presented
//!   (`middleware::auth`),
//!
//! so switching links off closes links that already exist and sessions
//! that are already open. The last of those is on the request path of
//! every visitor request, hence the cache: one entry per tenant, a few
//! seconds old at most, dropped at once in this process when the policy
//! is set. Another server process on the same database sees a change
//! within [`CACHE_TTL`], the same bound the hostname cache gives a tenant
//! suspension (`docs/architecture/multi-tenancy.md` § Known limits).
//!
//! Design: `docs/architecture/public-links-and-drops.md`.

use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::application::ports::authorization_ports::{AdminCallerPort, AuthorizationEngine};
use crate::application::ports::link_policy_ports::{LinkPolicy, LinkPolicyPort};
use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::{DEFAULT_TENANT_ID, TenantId};

/// How stale a cached policy may be in a process that did not set it.
pub const CACHE_TTL: Duration = Duration::from_secs(15);

pub struct LinkPolicyService {
    policies: Arc<dyn LinkPolicyPort>,
    cache: moka::sync::Cache<TenantId, LinkPolicy>,
}

impl LinkPolicyService {
    pub fn new(policies: Arc<dyn LinkPolicyPort>) -> Self {
        Self {
            policies,
            cache: moka::sync::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(CACHE_TTL)
                .build(),
        }
    }

    /// The tenant this task runs for. `None` only in multi-tenant mode
    /// outside a request: there is no tenant whose policy could allow
    /// anything.
    fn tenant() -> Option<TenantId> {
        tenant_context::current()
    }

    /// The policy in force for the current tenant: what it stored, or the
    /// default for the server's mode. With no tenant in scope, nothing is
    /// allowed.
    pub async fn effective(&self) -> Result<LinkPolicy, DomainError> {
        let Some(tenant) = Self::tenant() else {
            return Ok(LinkPolicy {
                links_enabled: false,
                drops_enabled: false,
                require_password: true,
                max_expiry_days: None,
            });
        };
        if let Some(hit) = self.cache.get(&tenant) {
            return Ok(hit);
        }
        let policy = self
            .policies
            .get()
            .await?
            .unwrap_or_else(|| LinkPolicy::default_for_mode(tenant_context::is_multi_tenant()));
        self.cache.insert(tenant, policy);
        Ok(policy)
    }

    /// The caller's tenant's policy, for its administrators.
    pub async fn get_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
    ) -> Result<LinkPolicy, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        self.effective().await
    }

    /// Replace the caller's tenant's policy. Takes effect at once in this
    /// process, for new links, existing links and open visitor sessions.
    pub async fn set_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        policy: LinkPolicy,
    ) -> Result<LinkPolicy, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        policy.validate()?;
        let tenant = Self::tenant().ok_or_else(|| {
            DomainError::internal_error("LinkPolicy", "no tenant in scope to set a policy for")
        })?;
        self.policies.set(policy, caller_id).await?;
        self.cache.invalidate(&tenant);
        tracing::info!(
            target: "audit",
            event = "tenancy.link_policy_set",
            caller_id = %caller_id,
            tenant_id = %tenant,
            links_enabled = policy.links_enabled,
            drops_enabled = policy.drops_enabled,
            require_password = policy.require_password,
            max_expiry_days = ?policy.max_expiry_days,
            "tenant public-link policy set",
        );
        Ok(policy)
    }

    /// For log lines: the tenant a refusal happened in.
    pub fn tenant_for_audit() -> TenantId {
        Self::tenant().unwrap_or(DEFAULT_TENANT_ID)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::link_policy_ports::MockLinkPolicyPort;

    fn stored(policy: Option<LinkPolicy>, reads: usize) -> LinkPolicyService {
        let mut port = MockLinkPolicyPort::new();
        port.expect_get().times(reads).returning(move || Ok(policy));
        LinkPolicyService::new(Arc::new(port))
    }

    const OPEN: LinkPolicy = LinkPolicy {
        links_enabled: true,
        drops_enabled: true,
        require_password: true,
        max_expiry_days: Some(7),
    };

    /// A stored policy is what applies; a second read is served from the
    /// cache (the mock allows exactly one database read).
    #[tokio::test]
    async fn the_stored_policy_applies_and_is_cached() {
        let svc = stored(Some(OPEN), 1);
        let t = TenantId(Uuid::from_u128(1));
        let (a, b) = tenant_context::scope(t, async {
            (
                svc.effective().await.unwrap(),
                svc.effective().await.unwrap(),
            )
        })
        .await;
        assert_eq!(a, OPEN);
        assert_eq!(b, OPEN);
    }

    /// The cache is per tenant: one tenant's answer is never another's.
    #[tokio::test]
    async fn the_cache_is_keyed_by_tenant() {
        let svc = stored(Some(OPEN), 2);
        for n in [1u128, 2] {
            let t = TenantId(Uuid::from_u128(n));
            tenant_context::scope(t, async { svc.effective().await.unwrap() }).await;
        }
    }
}
