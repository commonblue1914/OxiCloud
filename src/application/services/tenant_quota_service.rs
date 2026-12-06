//! Tenant storage quota: the platform operator sets it, the tenant's own
//! administrators see what their tenant stores against it.
//!
//! **Who may call this.**
//! * Setting and reading ANY tenant's quota is the platform operator's:
//!   the `/api/platform` nest declares the Owner role and admin scope,
//!   the multi-tenant layer admits it only on the default tenant's
//!   hostnames, and this service re-checks the latter
//!   ([`TenantAdminService::require_platform_context`]) — the same
//!   arrangement as the rest of tenant management.
//! * Reading the caller's OWN tenant is any administrator of that tenant
//!   (`AdminCallerPort::require_admin_caller`, as the other admin
//!   services do).
//!
//! The enforcement itself is not here: the upload gate reads the counters
//! in `StorageUsageService`, and pruning runs in the database. See
//! `docs/architecture/storage-quotas.md` § Tenant quota.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::ports::authorization_ports::{AdminCallerPort, AuthorizationEngine};
use crate::application::ports::tenant_ports::TenantDirectoryPort;
use crate::application::ports::tenant_quota_ports::{TenantQuotaPort, TenantStorage};
use crate::application::services::tenant_admin_service::TenantAdminService;
use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::{DEFAULT_TENANT_ID, TenantId};

pub struct TenantQuotaService {
    quotas: Arc<dyn TenantQuotaPort>,
    directory: Arc<dyn TenantDirectoryPort>,
}

impl TenantQuotaService {
    pub fn new(quotas: Arc<dyn TenantQuotaPort>, directory: Arc<dyn TenantDirectoryPort>) -> Self {
        Self { quotas, directory }
    }

    /// Set (`Some(bytes)`, > 0) or lift (`None` or `Some(0)`) a tenant's
    /// quota. If the tenant already stores more than the new quota, its
    /// oldest versions are pruned at once; its files are never touched,
    /// so a quota below the current content leaves the tenant over it
    /// and refusing new writes until it deletes something.
    pub async fn set_quota_with_perms(
        &self,
        caller_id: Uuid,
        tenant: TenantId,
        quota_bytes: Option<i64>,
    ) -> Result<TenantStorage, DomainError> {
        TenantAdminService::require_platform_context(caller_id, "set_quota")?;
        let quota_bytes = match quota_bytes {
            None | Some(0) => None,
            Some(q) if q > 0 => Some(q),
            Some(_) => {
                return Err(DomainError::validation_error(
                    "quota_bytes must be a positive number of bytes, or 0 / null for unlimited",
                ));
            }
        };
        if self.directory.get(tenant).await?.is_none() {
            return Err(DomainError::not_found("Tenant", tenant.to_string()));
        }

        let quotas = self.quotas.clone();
        let (storage, pruned) = tenant_context::scope(tenant, async move {
            quotas.set_quota(tenant, quota_bytes).await?;
            let pruned = quotas.prune(tenant).await?;
            let storage = quotas.storage(tenant).await?;
            Ok::<_, DomainError>((storage, pruned))
        })
        .await?;

        tracing::info!(
            target: "audit",
            event = "tenancy.quota_set",
            caller_id = %caller_id,
            tenant_id = %tenant,
            quota_bytes = ?quota_bytes,
            current_bytes = storage.current_bytes(),
            pruned_bytes = pruned,
            "tenant storage quota set",
        );
        Ok(storage)
    }

    /// Any tenant's quota and usage, for the platform operator.
    pub async fn storage_with_perms(
        &self,
        caller_id: Uuid,
        tenant: TenantId,
    ) -> Result<TenantStorage, DomainError> {
        TenantAdminService::require_platform_context(caller_id, "read_quota")?;
        let quotas = self.quotas.clone();
        tenant_context::scope(tenant, async move { quotas.storage(tenant).await }).await
    }

    /// The caller's own tenant's quota and usage, for its administrators.
    pub async fn own_tenant_storage_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
    ) -> Result<TenantStorage, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        // Single-tenant mode has no request scope: its one tenant is the
        // default one.
        let tenant = tenant_context::current().unwrap_or(DEFAULT_TENANT_ID);
        self.quotas.storage(tenant).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::tenant_ports::TenantRecord;
    use crate::application::ports::tenant_quota_ports::MockTenantQuotaPort;
    use crate::common::errors::ErrorKind;
    use crate::domain::entities::tenant::{Tenant, TenantState};

    struct OneTenant(TenantId);

    #[async_trait::async_trait]
    impl TenantDirectoryPort for OneTenant {
        async fn resolve_hostname(&self, _h: &str) -> Result<Option<Tenant>, DomainError> {
            Ok(None)
        }
        async fn list(&self) -> Result<Vec<TenantRecord>, DomainError> {
            Ok(vec![])
        }
        async fn get(&self, id: TenantId) -> Result<Option<TenantRecord>, DomainError> {
            Ok((id == self.0).then(|| TenantRecord {
                tenant: Tenant {
                    id,
                    slug: "acme".into(),
                    display_name: "Acme".into(),
                    state: TenantState::Active,
                },
                hostnames: vec![],
            }))
        }
        async fn create(
            &self,
            _s: &str,
            _d: &str,
            _h: &[String],
        ) -> Result<TenantRecord, DomainError> {
            unreachable!()
        }
        async fn set_state(&self, _id: TenantId, _s: TenantState) -> Result<(), DomainError> {
            unreachable!()
        }
    }

    fn acme() -> TenantId {
        TenantId(Uuid::from_u128(0xacde))
    }

    fn storage(quota: Option<i64>) -> TenantStorage {
        TenantStorage {
            tenant: acme(),
            quota_bytes: quota,
            used_bytes: 0,
            version_bytes: 0,
        }
    }

    /// Only the platform (default) tenant manages quotas: an Owner of any
    /// other tenant holds the same role, and must get a 404 rather than
    /// the power to raise its own ceiling.
    #[tokio::test]
    async fn quota_is_refused_outside_the_platform_tenant() {
        let svc = TenantQuotaService::new(
            Arc::new(MockTenantQuotaPort::new()),
            Arc::new(OneTenant(acme())),
        );
        let err = tenant_context::scope(
            acme(),
            svc.set_quota_with_perms(Uuid::new_v4(), acme(), Some(10)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn negative_quota_is_invalid_and_zero_lifts_it() {
        let mut port = MockTenantQuotaPort::new();
        port.expect_set_quota()
            .withf(|_, q| q.is_none())
            .times(1)
            .returning(|_, _| Ok(()));
        port.expect_prune().returning(|_| Ok(0));
        port.expect_storage().returning(|_| Ok(storage(None)));
        let svc = TenantQuotaService::new(Arc::new(port), Arc::new(OneTenant(acme())));

        let err = tenant_context::scope(
            DEFAULT_TENANT_ID,
            svc.set_quota_with_perms(Uuid::new_v4(), acme(), Some(-1)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);

        let s = tenant_context::scope(
            DEFAULT_TENANT_ID,
            svc.set_quota_with_perms(Uuid::new_v4(), acme(), Some(0)),
        )
        .await
        .expect("0 lifts the quota");
        assert_eq!(s.quota_bytes, None);
    }

    #[tokio::test]
    async fn unknown_tenant_is_not_found() {
        let svc = TenantQuotaService::new(
            Arc::new(MockTenantQuotaPort::new()),
            Arc::new(OneTenant(acme())),
        );
        let err = tenant_context::scope(
            DEFAULT_TENANT_ID,
            svc.set_quota_with_perms(Uuid::new_v4(), TenantId(Uuid::new_v4()), Some(10)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
    }
}
