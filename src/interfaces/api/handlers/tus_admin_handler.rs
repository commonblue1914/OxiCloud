//! A tenant's unfinished resumable uploads, for its administrators.
//!
//! * `GET    /api/admin/tenant/uploads`        list them (every user's).
//! * `DELETE /api/admin/tenant/uploads/{id}`   remove one.
//! * `DELETE /api/admin/tenant/uploads?expired=true`  remove every expired one now.
//!
//! This is OpenCloud's `storage-users uploads sessions` (list, `--expired`,
//! `--clean`), as an API and scoped to the caller's tenant. Administrators
//! can see and remove; they cannot continue someone else's upload (the
//! tus door stays creator-only).
//!
//! Thin: authenticate, parse, call `ResumableUploadService`, which owns
//! the admin check and the audit lines. The `/api/admin` nest declares
//! the role and scope (`routes.rs`). Admitted on every tenant's hostnames
//! (`middleware::tenant`, `/api/admin/tenant/*`): the uploads are the
//! tenant's own, and row-level security keeps every other tenant's out of
//! reach. See `docs/architecture/resumable-uploads.md`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::application::ports::resumable_upload_ports::{
    ResumableError, UploadRecord, UploadTarget,
};
use crate::application::services::resumable_upload_service::ResumableUploadService;
use crate::common::di::AppState;
use crate::interfaces::api::policy_router::{GatedRouter, delete, get};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;

const DEFAULT_LIMIT: i64 = 200;
const MAX_LIMIT: i64 = 1000;

/// Merged into the `/api/admin` nest (Admin role, admin scope).
pub fn admin_routes() -> GatedRouter<Arc<AppState>> {
    GatedRouter::new()
        .route("/tenant/uploads", get(list_unfinished_uploads))
        .route("/tenant/uploads", delete(clear_expired_uploads))
        .route("/tenant/uploads/{id}", delete(remove_unfinished_upload))
}

/// One unfinished resumable upload.
#[derive(Debug, Serialize, ToSchema)]
pub struct UnfinishedUploadDto {
    pub id: String,
    /// The user who created it (the only one who can continue it).
    pub user_id: String,
    pub filename: String,
    /// Target folder, for an upload that creates a file.
    pub folder_id: Option<String>,
    /// Target file, for an upload that is a new version of it.
    pub file_id: Option<String>,
    /// Declared total size in bytes.
    pub length: u64,
    /// Bytes received so far.
    pub offset: u64,
    /// `active` or `completing`.
    pub state: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub expired: bool,
}

impl From<UploadRecord> for UnfinishedUploadDto {
    fn from(r: UploadRecord) -> Self {
        let (folder_id, file_id) = match r.target {
            UploadTarget::Folder(f) => (Some(f.to_string()), None),
            UploadTarget::File(f) => (None, Some(f.to_string())),
        };
        Self {
            id: r.id.to_string(),
            user_id: r.user_id.to_string(),
            filename: r.filename,
            folder_id,
            file_id,
            length: r.length,
            offset: r.offset,
            state: r.state.as_str().to_string(),
            created_at: r.created_at,
            expires_at: r.expires_at,
            expired: r.expired,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UnfinishedUploadListDto {
    pub items: Vec<UnfinishedUploadDto>,
    /// Pass as `after` to read the next page; absent on the last page.
    pub next_after: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ExpiredUploadsClearedDto {
    /// Expired uploads removed (bytes and record).
    pub removed: u64,
    /// Expired uploads whose bytes could not be removed; they are kept
    /// and the cleanup job reports them.
    pub failed: u64,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ListUploadsQuery {
    /// `true`: only expired uploads. `false`: only live ones. Absent: both.
    pub expired: Option<bool>,
    /// Upload id to continue after (from `next_after`).
    pub after: Option<Uuid>,
    /// Page size, 1 to 1000 (default 200).
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct ClearUploadsQuery {
    /// Must be `true`: only expired uploads can be removed in bulk.
    pub expired: Option<bool>,
}

fn service(state: &AppState) -> Result<&Arc<ResumableUploadService>, AppError> {
    state
        .applications
        .resumable_upload_service
        .as_ref()
        .ok_or_else(|| AppError::not_implemented("Resumable uploads are not available"))
}

fn auth(
    state: &AppState,
) -> Result<
    &Arc<crate::application::services::auth_application_service::AuthApplicationService>,
    AppError,
> {
    state
        .auth_service
        .as_ref()
        .map(|a| &a.auth_application_service)
        .ok_or_else(|| AppError::internal_error("Auth service not configured"))
}

#[utoipa::path(
    get,
    path = "/api/admin/tenant/uploads",
    params(ListUploadsQuery),
    responses(
        (status = 200, body = UnfinishedUploadListDto, description = "Unfinished resumable uploads of this tenant, every user's, in id order"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn list_unfinished_uploads(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(query): Query<ListUploadsQuery>,
) -> Result<Json<UnfinishedUploadListDto>, AppError> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let records = service(&state)?
        .list_unfinished_with_perms(
            auth_user.id,
            auth(&state)?.as_ref(),
            state.authorization.as_ref(),
            query.expired,
            query.after,
            limit,
        )
        .await?;
    let next_after = (records.len() as i64 == limit)
        .then(|| records.last().map(|r| r.id.to_string()))
        .flatten();
    Ok(Json(UnfinishedUploadListDto {
        items: records.into_iter().map(Into::into).collect(),
        next_after,
    }))
}

#[utoipa::path(
    delete,
    path = "/api/admin/tenant/uploads/{id}",
    params(("id" = String, Path, description = "Upload id")),
    responses(
        (status = 204, description = "The upload and its bytes are removed"),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
        (status = 404, description = "No unfinished upload with this id in this tenant", body = crate::interfaces::errors::ApiErrorBody),
        (status = 423, description = "The upload is being completed right now", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "admin",
)]
pub async fn remove_unfinished_upload(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let svc = service(&state)?;
    let users = auth(&state)?;
    // Not a UUID = not an upload: the same 404 as an unknown id, but only
    // after the admin check has had its say.
    let Ok(id) = Uuid::parse_str(&id) else {
        svc.list_unfinished_with_perms(
            auth_user.id,
            users.as_ref(),
            state.authorization.as_ref(),
            None,
            None,
            1,
        )
        .await?;
        return Err(AppError::not_found(format!("Upload not found: {id}")));
    };
    match svc
        .remove_unfinished_with_perms(
            auth_user.id,
            users.as_ref(),
            state.authorization.as_ref(),
            id,
        )
        .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(ResumableError::Domain(e)) => Err(e.into()),
        Err(ResumableError::Completing) => Err(AppError::new(
            StatusCode::LOCKED,
            "This upload is being completed right now",
            "UploadCompleting",
        )),
        Err(other) => Err(AppError::internal_error(format!(
            "unexpected answer removing an upload: {other:?}"
        ))),
    }
}

#[utoipa::path(
    delete,
    path = "/api/admin/tenant/uploads",
    params(ClearUploadsQuery),
    responses(
        (status = 200, body = ExpiredUploadsClearedDto, description = "Every expired upload of this tenant was removed (or counted as failed)"),
        (status = 400, description = "`expired=true` is required", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "Authentication required"),
        (status = 403, description = "Administrator required"),
    ),
    tag = "admin",
)]
pub async fn clear_expired_uploads(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Query(query): Query<ClearUploadsQuery>,
) -> Result<Json<ExpiredUploadsClearedDto>, AppError> {
    let svc = service(&state)?;
    let users = auth(&state)?;
    if query.expired != Some(true) {
        // The admin check first, so a non-admin learns nothing here.
        svc.list_unfinished_with_perms(
            auth_user.id,
            users.as_ref(),
            state.authorization.as_ref(),
            None,
            None,
            1,
        )
        .await?;
        return Err(AppError::bad_request(
            "Only expired uploads can be removed in bulk: pass expired=true",
        ));
    }
    let done = svc
        .clear_expired_with_perms(auth_user.id, users.as_ref(), state.authorization.as_ref())
        .await?;
    Ok(Json(ExpiredUploadsClearedDto {
        removed: done.removed,
        failed: done.failed,
    }))
}
