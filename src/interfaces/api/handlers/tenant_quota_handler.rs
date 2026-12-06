//! Tenant storage quota endpoints.
//!
//! * `PUT  /api/platform/tenants/{id}/quota`   — platform operator sets or lifts it.
//! * `GET  /api/platform/tenants/{id}/storage` — platform operator reads any tenant's usage.
//! * `GET  /api/admin/tenant/storage`          — a tenant's administrators read their own.
//!
//! Thin: authenticate, parse, call `TenantQuotaService`, which owns every
//! decision. The gates the nests declare (`routes.rs`) are the first line;
//! the service is authoritative. See `docs/architecture/storage-quotas.md`
//! § Tenant quota.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use uuid::Uuid;

use crate::application::dtos::tenant_quota_dto::{SetTenantQuotaDto, TenantStorageDto};
use crate::application::services::tenant_quota_service::TenantQuotaService;
use crate::common::di::AppState;
use crate::domain::entities::tenant::TenantId;
use crate::infrastructure::repositories::pg::tenant_quota_pg_repository::TenantQuotaPgRepository;
use crate::interfaces::api::policy_router::{GatedRouter, get, put};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

/// Merged into the `/api/platform` nest (Owner role, admin scope).
pub fn platform_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/tenants/{id}/quota", put(set_tenant_quota))
        .route("/tenants/{id}/storage", get(get_tenant_storage))
}

/// Merged into the `/api/admin` nest (Admin role, admin scope). Admitted
/// on every tenant's hostnames (`middleware::tenant`).
pub fn admin_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/tenant/storage", get(get_own_tenant_storage))
}

fn service(state: &AppState) -> Result<TenantQuotaService, AppError> {
    let pool = state
        .db_pool
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Database not available"))?;
    Ok(TenantQuotaService::new(
        Arc::new(TenantQuotaPgRepository::new(pool.clone())),
        state.tenant_directory.clone(),
    ))
}

#[utoipa::path(
    put,
    path = "/api/platform/tenants/{id}/quota",
    params(("id" = String, Path, description = "Tenant UUID")),
    request_body = SetTenantQuotaDto,
    responses(
        (status = 200, body = TenantStorageDto, description = "Quota set; the tenant's oldest versions were pruned if it no longer fit"),
        (status = 400, description = "Negative quota", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such tenant, or not the platform tenant", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "platform",
)]
pub async fn set_tenant_quota(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Json(dto): Json<SetTenantQuotaDto>,
) -> Result<Json<TenantStorageDto>, AppError> {
    let storage = service(&state)?
        .set_quota_with_perms(auth_user.id, TenantId(id), dto.quota_bytes)
        .await?;
    Ok(Json(storage.into()))
}

#[utoipa::path(
    get,
    path = "/api/platform/tenants/{id}/storage",
    params(("id" = String, Path, description = "Tenant UUID")),
    responses(
        (status = 200, body = TenantStorageDto, description = "The tenant's quota and what it stores"),
        (status = 404, description = "No such tenant, or not the platform tenant", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "platform",
)]
pub async fn get_tenant_storage(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<TenantStorageDto>, AppError> {
    let storage = service(&state)?
        .storage_with_perms(auth_user.id, TenantId(id))
        .await?;
    Ok(Json(storage.into()))
}

#[utoipa::path(
    get,
    path = "/api/admin/tenant/storage",
    responses(
        (status = 200, body = TenantStorageDto, description = "This tenant's quota and what it stores"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn get_own_tenant_storage(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> Result<Json<TenantStorageDto>, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let storage = service(&state)?
        .own_tenant_storage_with_perms(
            auth_user.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
        )
        .await?;
    Ok(Json(storage.into()))
}
