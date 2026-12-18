//! A tenant's OCR switch.
//!
//! * `GET /api/admin/tenant/ocr` — the switch, and whether the server has OCR.
//! * `PUT /api/admin/tenant/ocr` — turn it on or off.
//!
//! Thin: authenticate, parse, call `OcrSettingService`, which owns the
//! admin check. The `/api/admin` nest declares the role and scope
//! (`routes.rs`); the service is authoritative. Admitted on every
//! tenant's hostnames (`middleware::tenant`): the switch is the tenant's
//! own. See `docs/architecture/content-extraction.md`.

use std::sync::Arc;

use axum::{Json, extract::State};

use crate::application::dtos::ocr_setting_dto::{OcrSettingDto, SetOcrSettingDto};
use crate::application::services::ocr_setting_service::OcrSettingService;
use crate::common::di::AppState;
use crate::infrastructure::repositories::pg::ocr_setting_pg_repository::OcrSettingPgRepository;
use crate::interfaces::api::policy_router::{GatedRouter, get, put};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

/// Merged into the `/api/admin` nest (Admin role, admin scope).
pub fn admin_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/tenant/ocr", get(get_ocr_setting))
        .route("/tenant/ocr", put(set_ocr_setting))
}

/// Built per request, as the tenant storage endpoint does: an admin
/// toggle is rare, and the content-index worker keeps its own cached
/// instance (stale for at most `ocr_setting_service::CACHE_TTL`).
fn service(state: &AppState) -> Result<OcrSettingService, AppError> {
    let pool = state
        .db_pool
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Database not available"))?;
    let config = &state.core.config;
    Ok(OcrSettingService::new(
        Arc::new(OcrSettingPgRepository::new(pool.clone())),
        config
            .content_search
            .tika_configured(config.features.enable_search),
    ))
}

#[utoipa::path(
    get,
    path = "/api/admin/tenant/ocr",
    responses(
        (status = 200, body = OcrSettingDto, description = "This organization's OCR switch (the default for the server's mode if never set), and whether the server has OCR"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn get_ocr_setting(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
) -> Result<Json<OcrSettingDto>, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let view = service(&state)?
        .get_with_perms(
            auth_user.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
        )
        .await?;
    Ok(Json(view.into()))
}

#[utoipa::path(
    put,
    path = "/api/admin/tenant/ocr",
    request_body = SetOcrSettingDto,
    responses(
        (status = 200, body = OcrSettingDto, description = "Switch set. On: new files go to OCR and existing ones are queued for it. Off: nothing more is sent; text already extracted stays searchable"),
        (status = 400, description = "Malformed body", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn set_ocr_setting(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Json(dto): Json<SetOcrSettingDto>,
) -> Result<Json<OcrSettingDto>, AppError> {
    let auth = state
        .auth_service
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))?;
    let view = service(&state)?
        .set_with_perms(
            auth_user.id,
            auth.auth_application_service.as_ref(),
            state.authorization.as_ref(),
            dto.enabled,
        )
        .await?;
    Ok(Json(view.into()))
}
