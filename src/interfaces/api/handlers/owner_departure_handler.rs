//! `POST /api/admin/users/{id}/handover` — "transfer now": hand a
//! deactivated user's personal drives over to a successor without deleting
//! the account.
//!
//! Thin: authenticate, parse, call `AuthApplicationService`, which keeps
//! the admin gates (not yourself, only users you outrank) and hands the
//! files to `OwnerDepartureService`. Naming a successor on delete and on
//! deactivation rides on the existing `DELETE /api/admin/users/{id}` and
//! `PUT /api/admin/users/{id}/active`. See
//! `docs/architecture/owner-departure.md`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State},
};
use uuid::Uuid;

use crate::application::dtos::owner_departure_dto::{HandoverDto, HandoverRequestDto};
use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, post};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

/// Merged into the `/api/admin` nest (Admin role, admin scope). Under
/// `/users`, so a tenant's own administrators reach it on their
/// hostnames (`middleware::tenant`).
pub fn admin_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new().route("/users/{id}/handover", post(hand_over_user_files))
}

#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/handover",
    params(("id" = String, Path, description = "User UUID (must be deactivated)")),
    request_body = HandoverRequestDto,
    responses(
        (status = 200, body = HandoverDto, description = "The personal drives are now extra drives of the successor"),
        (status = 400, description = "Not a valid successor (unknown, deactivated, external, or the user themself)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 403, description = "Caller does not outrank the user", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such user", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "The user is still active, or has no personal drive", body = crate::interfaces::errors::ApiErrorBody),
        (status = 507, description = "The successor's quota cannot hold the drives; nothing changed", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "admin",
)]
pub async fn hand_over_user_files(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
    Json(dto): Json<HandoverRequestDto>,
) -> Result<Json<HandoverDto>, AppError> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::bad_request("Invalid UUID"))?;
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let handover = auth
        .auth_application_service
        .hand_over_user_files_admin(auth_user.id, id, dto.successor_id)
        .await
        .map_err(AppError::from)?;
    Ok(Json(HandoverDto::from(&handover)))
}
