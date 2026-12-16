//! tus 1.0.0 on the NextCloud WebDAV paths.
//!
//! ```text
//! POST              dav/files/{user}/{folder}/     create an upload in that folder
//! HEAD PATCH DELETE dav/uploads/{user}/tus/{id}    the upload itself
//! ```
//!
//! The capabilities advertise `files.tus_support`, and a client that reads
//! it (the ownCloud and OpenCloud family; NextCloud's own clients do not)
//! POSTs its uploads to the WebDAV folder instead of using NextCloud's
//! chunked protocol. So the advertisement and this door go together.
//!
//! This is the door of `interfaces/api/handlers/tus_handler.rs` under
//! another address: the protocol, quotas and completion are that code. What
//! is decided here is only what a path means: which folder, whether the
//! name is taken, and the WebDAV preconditions (`If-Match`, `If-None-Match`,
//! `If`, locks), which hold as they do for a PUT. Locks are looked at again
//! on every PATCH: an upload can be open for a day, and somebody may have
//! locked its file since.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use uuid::Uuid;

use crate::application::ports::file_ports::FileRetrievalUseCase;
use crate::application::ports::folder_ports::FolderUseCase;
use crate::application::ports::resumable_upload_ports::{StalePolicy, UploadTarget};
use crate::application::services::resumable_upload_service::ResumableUploadService;
use crate::common::di::AppState;
use crate::domain::services::authorization::Subject;
use crate::infrastructure::services::path_resolver_service::ResolvedResource;
use crate::interfaces::api::handlers::tus_handler::{
    UploadPlace, create_upload, declared_filename, parse_id, service, tus_delete, tus_error,
    tus_head, tus_patch,
};
use crate::interfaces::api::handlers::webdav_handler::{
    PutTarget, enforce_native_lock, if_none_match_precondition_fails, put_target,
};
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;
use crate::interfaces::nextcloud::session::NcSession;
use crate::interfaces::nextcloud::webdav_handler::{
    nc_id_of, nc_resolve_or_fallback, nc_to_internal_path,
};

/// The `{upload_id}` segment under which tus uploads live. A NextCloud
/// chunked session may carry the same name: the `Tus-Resumable` header
/// tells the two apart.
pub const TUS_SEGMENT: &str = "tus";

/// POST on a folder: create an upload for a file in it.
pub async fn handle_create(
    state: Arc<AppState>,
    req: Request<Body>,
    session: &NcSession,
    subpath: &str,
) -> Result<Response, AppError> {
    let chroot = session.require_chroot()?;
    let folder_path = nc_to_internal_path(chroot, subpath)?;
    let Some(ResolvedResource::Folder(folder)) =
        nc_resolve_or_fallback(&state, &folder_path, chroot.drive_id).await
    else {
        return Err(AppError::not_found("Resource not found"));
    };
    // Folders inside an external mount have ids that are not UUIDs; the
    // mount's own root is refused by the shared code.
    let folder_id = Uuid::parse_str(&folder.id).map_err(|_| {
        AppError::bad_request("Resumable uploads into an external mount are not supported")
    })?;

    let headers = req.headers().clone();
    // No usable name: leave it to the shared code to say so.
    let name = declared_filename(&headers)
        .and_then(|raw| ResumableUploadService::base_name(&raw).ok())
        .unwrap_or_default();
    let path = format!("{}/{}", folder_path.trim_end_matches('/'), name);
    let existing = if name.is_empty() {
        None
    } else {
        state
            .applications
            .file_retrieval_service
            .get_file_by_path(&path, chroot.drive_id)
            .await
            .ok()
    };

    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(locked) = enforce_native_lock(
        &state.webdav_lock_store,
        chroot.drive_id,
        text("if"),
        &path,
        existing.as_ref().map(|f| f.etag.as_str()),
    ) {
        return Ok(locked);
    }
    // `*` = only if the name is free. Unread, it let the upload replace a
    // file the client had asked not to touch.
    if let Some(value) = text("if-none-match")
        && if_none_match_precondition_fails(value, existing.as_ref().map(|f| f.etag.as_str()))
    {
        return Ok(StatusCode::PRECONDITION_FAILED.into_response());
    }
    let (target, base_hash) = match put_target(
        text("if-match"),
        text("if"),
        existing.as_ref(),
        StalePolicy::Fail,
    ) {
        Some(PutTarget::Matching {
            file_id,
            content_hash,
            ..
        }) => {
            let file_id = Uuid::parse_str(&file_id)
                .map_err(|_| AppError::internal_error("a stored file has an invalid id"))?;
            (UploadTarget::File(file_id), Some(content_hash))
        }
        Some(_) => (UploadTarget::Folder(folder_id), None),
        None => return Ok(StatusCode::PRECONDITION_FAILED.into_response()),
    };

    let place = UploadPlace {
        target,
        base_hash,
        url_prefix: format!(
            "{}/remote.php/dav/uploads/{}/{TUS_SEGMENT}",
            crate::common::config::server_base_path(),
            urlencoding::encode(&session.raw_username),
        ),
    };
    let caller = AuthUser(session.user.clone());
    let resp = create_upload(state.clone(), caller, headers, req, Some(place)).await;
    Ok(with_nc_file_id(&state, resp).await)
}

/// HEAD, PATCH and DELETE on an upload created by [`handle_create`] (or,
/// for the same caller, at `/api/uploads/tus`: it is one store).
pub async fn handle_upload(
    state: Arc<AppState>,
    req: Request<Body>,
    session: &NcSession,
    id: &str,
) -> Response {
    let caller = AuthUser(session.user.clone());
    let headers = req.headers().clone();
    if req.method() == "PATCH"
        && let Err(refused) = require_unlocked(&state, session, id, &headers).await
    {
        return refused;
    }
    let id = Path(id.to_string());
    let shared = State(state.clone());
    let resp = match req.method().as_str() {
        "HEAD" => tus_head(shared, caller, id, headers).await,
        "PATCH" => tus_patch(shared, caller, id, headers, req).await,
        "DELETE" => tus_delete(shared, caller, id, headers).await,
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    with_nc_file_id(&state, resp).await
}

/// Refuse a PATCH while its destination is locked and the client does not
/// present the lock. Nothing of the body is stored, so the client can send
/// the same request again once the lock is gone.
async fn require_unlocked(
    state: &AppState,
    session: &NcSession,
    id: &str,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let record = service(state)?
        .status(session.user.id, parse_id(id)?)
        .await
        .map_err(tus_error)?;
    let caller = Subject::User(session.user.id);
    // A destination that is gone, or no longer the caller's to see, is for
    // the completion to refuse.
    let (drive_id, path) = match record.target {
        UploadTarget::Folder(folder_id) => {
            let Ok(folder) = state
                .applications
                .folder_service
                .get_folder_with_perms(&folder_id.to_string(), caller)
                .await
            else {
                return Ok(());
            };
            let path = format!("{}/{}", folder.path.trim_end_matches('/'), record.filename);
            (folder.drive_id, path)
        }
        UploadTarget::File(file_id) => {
            let Ok(file) = state
                .applications
                .file_retrieval_service
                .get_file_with_perms(&file_id.to_string(), caller)
                .await
            else {
                return Ok(());
            };
            let Some(folder_id) = file.folder_id.as_deref() else {
                return Ok(());
            };
            let Ok(folder) = state
                .applications
                .folder_service
                .get_folder(folder_id)
                .await
            else {
                return Ok(());
            };
            (folder.drive_id, file.path)
        }
    };
    let etag = state
        .applications
        .file_retrieval_service
        .get_file_by_path(path.trim_start_matches('/'), drive_id)
        .await
        .ok()
        .map(|f| f.etag);
    let if_header = headers.get("if").and_then(|v| v.to_str().ok());
    match enforce_native_lock(
        &state.webdav_lock_store,
        drive_id,
        if_header,
        &path,
        etag.as_deref(),
    ) {
        Some(locked) => Err(locked),
        None => Ok(()),
    }
}

/// The shared door names the stored file by its own id. On this surface
/// `OC-FileId` is the `oc:id` that PROPFIND reports, and a client files
/// the upload under it.
async fn with_nc_file_id(state: &AppState, mut resp: Response) -> Response {
    let Some(file_id) = resp
        .headers()
        .get("x-oxicloud-file-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    else {
        return resp;
    };
    resp.headers_mut().remove("oc-fileid");
    if let Some(nc) = state.nextcloud.as_ref()
        && let Ok(ids) = nc.file_ids.get_or_create_file_ids(&[&file_id]).await
        && let Some(id) = nc_id_of(&ids, &file_id)
        && let Ok(value) = HeaderValue::from_str(&nc.file_ids.format_oc_id(id))
    {
        resp.headers_mut().insert("oc-fileid", value);
    }
    if let Some(etag) = resp.headers().get(header::ETAG).cloned() {
        resp.headers_mut().insert("oc-etag", etag);
    }
    resp
}
