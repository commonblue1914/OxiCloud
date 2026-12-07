//! `/api/platform/tenants` — tenant management for the platform operator.
//!
//! Thin: authenticate, parse, call `TenantAdminService`, which owns every
//! decision. The route declaration (`routes.rs`) carries the Owner + admin
//! scope gate; the multi-tenant layer admits `/api/platform/*` only on the
//! default tenant's hostnames. See `docs/architecture/multi-tenancy.md`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use uuid::Uuid;

use crate::application::dtos::tenant_dto::{CreateTenantDto, CreateTenantResponseDto, TenantDto};
use crate::application::services::tenant_admin_service::{CreateTenantRequest, TenantAdminService};
use crate::common::di::AppState;
use crate::domain::entities::tenant::{TenantId, TenantState};
use crate::interfaces::api::policy_router::{GatedRouter, get, post};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

pub fn platform_tenant_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/tenants", get(list_tenants))
        .route("/tenants", post(create_tenant))
        .route("/tenants/{id}/suspend", post(suspend_tenant))
        .route("/tenants/{id}/activate", post(activate_tenant))
        .merge(super::tenant_quota_handler::platform_routes())
}

fn service(state: &AppState) -> Result<TenantAdminService, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    Ok(TenantAdminService::new(
        state.tenant_directory.clone(),
        auth.auth_application_service.clone(),
    ))
}

#[utoipa::path(
    get,
    path = "/api/platform/tenants",
    responses(
        (status = 200, body = Vec<TenantDto>, description = "Every tenant with its hostnames"),
        (status = 404, description = "Not the platform tenant", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "platform",
)]
pub async fn list_tenants(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> Result<impl IntoResponse, AppError> {
    let tenants = service(&state)?
        .list_tenants_with_perms(auth_user.id)
        .await?;
    Ok(Json(
        tenants.into_iter().map(TenantDto::from).collect::<Vec<_>>(),
    ))
}

#[utoipa::path(
    post,
    path = "/api/platform/tenants",
    request_body = CreateTenantDto,
    responses(
        (status = 201, body = CreateTenantResponseDto, description = "Tenant and its owner created"),
        (status = 400, description = "Invalid slug, hostname, or owner details", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Not the platform tenant", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "Slug or hostname already registered", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "platform",
)]
pub async fn create_tenant(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(dto): Json<CreateTenantDto>,
) -> Result<impl IntoResponse, AppError> {
    let (tenant, owner) = service(&state)?
        .create_tenant_with_perms(
            auth_user.id,
            CreateTenantRequest {
                slug: dto.slug,
                display_name: dto.display_name,
                hostnames: dto.hostnames,
                owner_username: dto.owner_username,
                owner_email: dto.owner_email,
                owner_password: dto.owner_password,
            },
        )
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreateTenantResponseDto {
            tenant: tenant.into(),
            owner,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/api/platform/tenants/{id}/suspend",
    params(("id" = String, Path, description = "Tenant UUID")),
    responses(
        (status = 200, body = TenantDto, description = "Tenant suspended; its hostnames answer 403"),
        (status = 400, description = "The default tenant cannot be suspended", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such tenant, or not the platform tenant", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "platform",
)]
pub async fn suspend_tenant(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, AppError> {
    let t = service(&state)?
        .set_tenant_state_with_perms(auth_user.id, TenantId(id), TenantState::Suspended)
        .await?;
    Ok(Json(TenantDto::from(t)))
}

#[utoipa::path(
    post,
    path = "/api/platform/tenants/{id}/activate",
    params(("id" = String, Path, description = "Tenant UUID")),
    responses(
        (status = 200, body = TenantDto, description = "Tenant active again"),
        (status = 404, description = "No such tenant, or not the platform tenant", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "platform",
)]
pub async fn activate_tenant(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, AppError> {
    let t = service(&state)?
        .set_tenant_state_with_perms(auth_user.id, TenantId(id), TenantState::Active)
        .await?;
    Ok(Json(TenantDto::from(t)))
}
