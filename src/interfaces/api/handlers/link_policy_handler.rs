//! A tenant's public-link policy.
//!
//! * `GET /api/admin/tenant/link-policy` — the policy in force.
//! * `PUT /api/admin/tenant/link-policy` — replace it.
//!
//! Thin: authenticate, parse, call `LinkPolicyService`, which owns the
//! admin check. The `/api/admin` nest declares the role and scope
//! (`routes.rs`); the service is authoritative. Admitted on every
//! tenant's hostnames (`middleware::tenant`): the policy is the tenant's
//! own. See `docs/architecture/public-links-and-drops.md`.

use std::sync::Arc;

use axum::{Json, extract::State};

use crate::application::dtos::link_policy_dto::LinkPolicyDto;
use crate::application::services::link_policy_service::LinkPolicyService;
use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, get, put};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

/// Merged into the `/api/admin` nest (Admin role, admin scope).
pub fn admin_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/tenant/link-policy", get(get_link_policy))
        .route("/tenant/link-policy", put(set_link_policy))
}

fn service(state: &AppState) -> Result<&Arc<LinkPolicyService>, AppError> {
    state
        .share_service
        .as_ref()
        .map(|s| s.link_policy())
        .ok_or_else(|| AppError::not_found("File sharing is not enabled on this server"))
}

#[utoipa::path(
    get,
    path = "/api/admin/tenant/link-policy",
    responses(
        (status = 200, body = LinkPolicyDto, description = "This tenant's public-link policy (the default for the server's mode if none was set)"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn get_link_policy(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> Result<Json<LinkPolicyDto>, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let policy = service(&state)?
        .get_with_perms(
            auth_user.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
        )
        .await?;
    Ok(Json(policy.into()))
}

#[utoipa::path(
    put,
    path = "/api/admin/tenant/link-policy",
    request_body = LinkPolicyDto,
    responses(
        (status = 200, body = LinkPolicyDto, description = "Policy replaced. Takes effect at once for new links, existing links and open visitor sessions"),
        (status = 400, description = "max_expiry_days out of range", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn set_link_policy(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(dto): Json<LinkPolicyDto>,
) -> Result<Json<LinkPolicyDto>, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let policy = service(&state)?
        .set_with_perms(
            auth_user.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
            dto.into(),
        )
        .await?;
    Ok(Json(policy.into()))
}
