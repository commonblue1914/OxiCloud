//! `/api/files/{id}/versions` — a file's content history.
//!
//! Thin: authenticate, call `FileVersionService`, which owns every
//! decision (Read on the file to list or download, Update to restore or
//! delete). Mounted only when `OXICLOUD_ENABLE_FILE_VERSIONS` is on.
//! See `docs/architecture/file-versions.md`.

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::Response,
};

use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::file_version_dto::FileVersionDto;
use crate::application::services::file_version_service::{FileVersionService, VersionContent};
use crate::common::di::AppState;
use crate::interfaces::api::handlers::file_handler::build_content_disposition;
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

fn service(state: &AppState) -> Result<&Arc<FileVersionService>, AppError> {
    // Unreachable in practice: the routes are not mounted without the
    // service. Belt and braces, not the gate.
    state
        .applications
        .file_version_service
        .as_ref()
        .ok_or_else(|| AppError::not_found("File versions are disabled"))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions",
    params(("id" = String, Path, description = "File ID")),
    responses(
        (status = 200, body = Vec<FileVersionDto>, description = "The file's versions, newest first. The current content is the file itself and is not listed."),
        (status = 404, description = "File not found or not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "files"
)]
pub async fn list_file_versions(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<FileVersionDto>>, AppError> {
    Ok(Json(
        service(&state)?.list_with_perms(auth_user.id, &id).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/api/files/{id}/versions/{version_id}/content",
    params(
        ("id" = String, Path, description = "File ID"),
        ("version_id" = String, Path, description = "Version ID"),
    ),
    responses(
        (status = 200, content_type = "application/octet-stream", description = "The version's exact bytes, as an attachment"),
        (status = 404, description = "File or version not found, or file not readable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "files"
)]
pub async fn download_file_version(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path((id, version_id)): Path<(String, String)>,
) -> Result<Response, AppError> {
    version_content_response(
        service(&state)?
            .content_with_perms(auth_user.id, &id, &version_id)
            .await?,
    )
}

/// A version's bytes as a download. Shared with the NextCloud versions
/// endpoint.
pub(crate) fn version_content_response(content: VersionContent) -> Result<Response, AppError> {
    let v = &content.version;
    // Always an attachment: a version is downloaded for recovery, never
    // previewed, so it never needs the inline allowlist at all.
    let disposition = build_content_disposition(&content.file_name, &v.mime_type, false);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, &v.mime_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, v.size)
        // Content-addressed: a version's bytes can never change.
        .header(header::ETAG, format!("\"{}\"", v.blob_hash))
        .header(header::CACHE_CONTROL, "private, max-age=0, must-revalidate")
        .header("X-Content-Hash", &v.blob_hash)
        .body(Body::from_stream(content.stream))
        .map_err(|e| AppError::internal_error(format!("version response: {e}")))
}

#[utoipa::path(
    post,
    path = "/api/files/{id}/versions/{version_id}/restore",
    params(
        ("id" = String, Path, description = "File ID"),
        ("version_id" = String, Path, description = "Version ID"),
    ),
    responses(
        (status = 200, body = FileDto, description = "The file, whose current content is now the restored version's. The content it replaced became a version."),
        (status = 404, description = "File or version not found, or file not writable", body = crate::interfaces::errors::ApiErrorBody),
        (status = 507, description = "Storage quota exceeded", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "files"
)]
pub async fn restore_file_version(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path((id, version_id)): Path<(String, String)>,
) -> Result<Json<FileDto>, AppError> {
    Ok(Json(
        service(&state)?
            .restore_with_perms(auth_user.id, &id, &version_id)
            .await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/api/files/{id}/versions/{version_id}",
    params(
        ("id" = String, Path, description = "File ID"),
        ("version_id" = String, Path, description = "Version ID"),
    ),
    responses(
        (status = 204, description = "Version deleted; its bytes no longer count against quota"),
        (status = 404, description = "File or version not found, or file not writable", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "files"
)]
pub async fn delete_file_version(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path((id, version_id)): Path<(String, String)>,
) -> Result<StatusCode, AppError> {
    service(&state)?
        .delete_with_perms(auth_user.id, &id, &version_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
