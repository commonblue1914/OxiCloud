//! Tenant management for the platform operator: create a tenant with its
//! hostnames and first owner, list tenants, suspend and reactivate them.
//!
//! **Who may call this.** The route declares the role and scope gate
//! (`Owner`, `admin` scope) and the multi-tenant layer only lets
//! `/api/platform/*` through on the default tenant's hostnames. The service
//! re-checks the second fact itself ([`require_platform_context`]) because
//! it is what makes an Owner a *platform* owner: every tenant has an Owner,
//! and only the default tenant's may touch other tenants.
//!
//! See `docs/architecture/multi-tenancy.md`.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::user_dto::PublicUserDto;
use crate::application::ports::tenant_ports::{
    TenantDirectoryPort, TenantRecord, is_valid_slug, normalize_hostname,
};
use crate::application::services::auth_application_service::AuthApplicationService;
use crate::common::errors::{DomainError, ErrorKind};
use crate::common::tenant_context;
use crate::domain::entities::tenant::{TenantId, TenantState};

pub struct CreateTenantRequest {
    pub slug: String,
    pub display_name: String,
    pub hostnames: Vec<String>,
    pub owner_username: String,
    pub owner_email: String,
    pub owner_password: String,
}

pub struct TenantAdminService {
    directory: Arc<dyn TenantDirectoryPort>,
    auth: Arc<AuthApplicationService>,
}

impl TenantAdminService {
    pub fn new(directory: Arc<dyn TenantDirectoryPort>, auth: Arc<AuthApplicationService>) -> Self {
        Self { directory, auth }
    }

    pub(crate) fn require_platform_context(
        caller_id: Uuid,
        action: &'static str,
    ) -> Result<(), DomainError> {
        match tenant_context::current() {
            Some(t) if t.is_default() => Ok(()),
            other => {
                tracing::info!(
                    target: "audit",
                    event = "authz.denied",
                    reason = "not_platform_tenant",
                    caller_id = %caller_id,
                    action = action,
                    request_tenant = ?other.map(|t| t.to_string()),
                    "👮🏻‍♂️ tenant management refused outside the platform (default) tenant",
                );
                Err(DomainError::new(
                    ErrorKind::NotFound,
                    "Tenant",
                    "Not available on this server",
                ))
            }
        }
    }

    pub async fn list_tenants_with_perms(
        &self,
        caller_id: Uuid,
    ) -> Result<Vec<TenantRecord>, DomainError> {
        Self::require_platform_context(caller_id, "list")?;
        self.directory.list().await
    }

    /// Create a tenant, register its hostnames, and create its first Owner
    /// inside the new tenant. If the owner cannot be created the tenant is
    /// left SUSPENDED rather than half-usable, and the error says so.
    pub async fn create_tenant_with_perms(
        &self,
        caller_id: Uuid,
        req: CreateTenantRequest,
    ) -> Result<(TenantRecord, PublicUserDto), DomainError> {
        Self::require_platform_context(caller_id, "create")?;
        if !is_valid_slug(&req.slug) {
            return Err(DomainError::validation_error(
                "slug must be 2-63 characters of a-z, 0-9 and '-', not starting or ending with '-'",
            ));
        }
        let display_name = req.display_name.trim();
        if display_name.is_empty() || display_name.len() > 200 {
            return Err(DomainError::validation_error(
                "display_name must be 1-200 characters",
            ));
        }
        if req.hostnames.is_empty() {
            return Err(DomainError::validation_error(
                "at least one hostname is required",
            ));
        }
        let mut hostnames = Vec::with_capacity(req.hostnames.len());
        for raw in &req.hostnames {
            let host = normalize_hostname(raw)
                .filter(|h| {
                    h.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
                })
                .ok_or_else(|| {
                    DomainError::validation_error(format!("invalid hostname `{raw}`"))
                })?;
            if !hostnames.contains(&host) {
                hostnames.push(host);
            }
        }

        let record = self
            .directory
            .create(&req.slug, display_name, &hostnames)
            .await?;
        let tenant_id = record.tenant.id;

        // The owner is created INSIDE the new tenant: every row it and its
        // lifecycle hooks write (user, membership, personal drive, home
        // folder) takes this tenant from the connection.
        let owner = tenant_context::scope(
            tenant_id,
            self.auth.setup_create_admin(
                req.owner_username.clone(),
                req.owner_email.clone(),
                req.owner_password,
            ),
        )
        .await;
        let owner = match owner {
            Ok(o) => o,
            Err(e) => {
                let _ = self
                    .directory
                    .set_state(tenant_id, TenantState::Suspended)
                    .await;
                tracing::warn!(
                    target: "audit",
                    event = "tenancy.tenant_create_failed",
                    reason = "owner_not_created",
                    caller_id = %caller_id,
                    tenant_id = %tenant_id,
                    error = %e,
                    "tenant created but its owner could not be; tenant left suspended",
                );
                return Err(DomainError::new(
                    e.kind,
                    "Tenant",
                    format!(
                        "tenant `{}` was created but its owner could not be ({}); it is suspended",
                        req.slug, e.message
                    ),
                ));
            }
        };
        tracing::info!(
            target: "audit",
            event = "tenancy.tenant_created",
            caller_id = %caller_id,
            tenant_id = %tenant_id,
            slug = %req.slug,
            hostnames = ?hostnames,
            owner_id = %owner.id,
            "tenant created",
        );
        Ok((record, owner))
    }

    pub async fn set_tenant_state_with_perms(
        &self,
        caller_id: Uuid,
        tenant: TenantId,
        state: TenantState,
    ) -> Result<TenantRecord, DomainError> {
        Self::require_platform_context(caller_id, "set_state")?;
        // Suspending the platform tenant would lock its operator out of the
        // only place a suspension can be undone.
        if tenant.is_default() && state != TenantState::Active {
            return Err(DomainError::new(
                ErrorKind::InvalidInput,
                "Tenant",
                "the default tenant cannot be suspended",
            ));
        }
        self.directory.set_state(tenant, state).await?;
        tracing::info!(
            target: "audit",
            event = "tenancy.tenant_state_changed",
            caller_id = %caller_id,
            tenant_id = %tenant,
            state = state.as_str(),
            "tenant state changed",
        );
        self.directory
            .get(tenant)
            .await?
            .ok_or_else(|| DomainError::not_found("Tenant", tenant.to_string()))
    }
}
