use std::sync::Arc;
use uuid::Uuid;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use utoipa::ToSchema;

use crate::application::dtos::share_dto::{DropReceiptDto, ShareDto};
use crate::application::services::share_drop_service::{DropError, ShareDropService};
use crate::application::services::share_service::ShareService;
use crate::common::di::AppState;
use crate::infrastructure::repositories::pg::share_drop_pg_repository::ShareDropPgRepository;
use crate::infrastructure::services::{share_ring, share_unlock_cookie};
use crate::interfaces::upload_ingest;
use crate::{
    application::{
        dtos::share_dto::{CreateShareDto, UpdateShareDto},
        ports::share_ports::ShareUseCase,
    },
    common::errors::ErrorKind,
    domain::entities::share::ShareItemType,
    interfaces::errors::AppError,
    interfaces::middleware::auth::AuthUser,
};

fn unlock_jwt_from_headers(headers: &HeaderMap, share_token: &str) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(|cookie_header| {
            share_unlock_cookie::extract_from_cookie_header(cookie_header, share_token)
        })
}

/// Put the link's URL on the hostname the request arrived on (multi-tenant
/// mode; a no-op otherwise). See `ShareService::url_on_host`.
fn localize(share_use_case: &ShareService, headers: &HeaderMap, mut dto: ShareDto) -> ShareDto {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    if let Some(url) = share_use_case.url_on_host(host, &dto.token) {
        dto.url = url;
    }
    dto
}

/// Attach the visitor's share ring to a successful unlock response.
///
/// Both unlock paths end here — the password-less `GET /api/s/{token}` and the
/// `POST /api/s/{token}/verify` that accepted a password — because "the share
/// opened" is the single condition that earns a ring, and duplicating the
/// cookie construction across the two would let them drift.
///
/// Failure is silent by design: a visitor who cannot receive the ring still
/// gets the share metadata and the legacy `/api/s/*` endpoints. The ring only
/// unlocks the *normal* API, so its absence degrades features, not access.
fn attach_ring_cookie(
    share_use_case: &ShareService,
    headers: &HeaderMap,
    share_id: &str,
    response: &mut Response,
) {
    let Ok(share_id) = Uuid::parse_str(share_id) else {
        return;
    };
    let existing = headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(share_ring::extract_from_cookie_header);

    match share_use_case.grant_ring(existing, share_id) {
        Ok(jwt) => {
            let cookie = share_ring::build_set_cookie(&jwt, share_ring::DEFAULT_TTL_SECS);
            if let Ok(value) = header::HeaderValue::from_str(&cookie) {
                // `append`, not `insert`: `/verify` also sets the legacy
                // per-share unlock cookie, and the two must both survive.
                response.headers_mut().append(header::SET_COOKIE, value);
            }
        }
        Err(e) => {
            tracing::warn!(
                target: "oxicloud::shares",
                share_id = %share_id,
                error = %e,
                "failed to mint share ring — visitor falls back to legacy share endpoints"
            );
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct GetSharesQuery {
    pub page: Option<usize>,
    pub per_page: Option<usize>,
    pub item_id: Option<String>,
    pub item_type: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct VerifyPasswordRequest {
    pub password: String,
}

/// Create a new shared link
#[utoipa::path(
    post,
    path = "/api/shares",
    request_body = CreateShareDto,
    responses(
        (status = 201, description = "Share created", body = crate::application::dtos::share_dto::ShareDto),
        (status = 400, description = "Bad request", body = crate::interfaces::errors::ApiErrorBody)
    ),
    tag = "shares"
)]
pub async fn create_shared_link(
    State(share_use_case): State<Arc<ShareService>>,
    auth_user: AuthUser,
    headers: HeaderMap,
    Json(dto): Json<CreateShareDto>,
) -> impl IntoResponse {
    match share_use_case.create_shared_link(auth_user.id, dto).await {
        Ok(share) => (
            StatusCode::CREATED,
            Json(localize(&share_use_case, &headers, share)),
        )
            .into_response(),
        Err(err) => AppError::from(err).into_response(),
    }
}

/// Get information about a specific shared link by ID
#[utoipa::path(
    get,
    path = "/api/shares/{id}",
    params(("id" = String, Path, description = "Share ID")),
    responses(
        (status = 200, description = "Share details", body = crate::application::dtos::share_dto::ShareDto),
        (status = 404, description = "Share not found", body = crate::interfaces::errors::ApiErrorBody)
    ),
    tag = "shares"
)]
pub async fn get_shared_link(
    State(share_use_case): State<Arc<ShareService>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let id = match Uuid::parse_str(&id) {
        Ok(id) => id,
        Err(_) => return AppError::bad_request("Invalid UUID").into_response(),
    };
    match share_use_case.get_shared_link(id, auth_user.id).await {
        Ok(share) => (
            StatusCode::OK,
            Json(localize(&share_use_case, &headers, share)),
        )
            .into_response(),
        Err(err) => AppError::from(err).into_response(),
    }
}

/// Get all shared links created by the current user.
/// Supports optional filtering by item_id + item_type query params.
#[utoipa::path(
    get,
    path = "/api/shares",
    params(
        ("page" = Option<usize>, Query, description = "1-based page number (default 1). Ignored when item_id + item_type are both given"),
        ("per_page" = Option<usize>, Query, description = "Items per page (default 20). Ignored when item_id + item_type are both given"),
        ("item_id" = Option<String>, Query, description = "Return only shares for this item. Must be sent together with item_type"),
        ("item_type" = Option<String>, Query, description = "Item kind for item_id — `file` or `folder`. An unknown value returns 400"),
    ),
    responses(
        (status = 200, description = "List of shares", body = Vec<crate::application::dtos::share_dto::ShareDto>)
    ),
    tag = "shares"
)]
pub async fn get_user_shares(
    State(share_use_case): State<Arc<ShareService>>,
    auth_user: AuthUser,
    Query(query): Query<GetSharesQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let user_id = auth_user.id;
    let localize_all = |shares: Vec<ShareDto>| -> Vec<ShareDto> {
        shares
            .into_iter()
            .map(|s| localize(&share_use_case, &headers, s))
            .collect()
    };

    // If both item_id and item_type are provided, return shares for that specific item
    if let (Some(item_id), Some(item_type_str)) = (&query.item_id, &query.item_type) {
        let item_type = match ShareItemType::try_from(item_type_str.as_str()) {
            Ok(t) => t,
            Err(_) => {
                return AppError::bad_request(format!("Invalid item_type: {}", item_type_str))
                    .into_response();
            }
        };
        return match share_use_case
            .get_shared_links_for_item(item_id, &item_type, user_id)
            .await
        {
            Ok(shares) => (StatusCode::OK, Json(localize_all(shares))).into_response(),
            Err(err) => AppError::from(err).into_response(),
        };
    }

    // Default: paginated list of all user shares
    let page = query.page.unwrap_or(1);
    let per_page = query.per_page.unwrap_or(20);

    match share_use_case
        .get_user_shared_links(user_id, page, per_page)
        .await
    {
        Ok(mut shares) => {
            shares.items = localize_all(std::mem::take(&mut shares.items));
            (StatusCode::OK, Json(shares)).into_response()
        }
        Err(err) => AppError::from(err).into_response(),
    }
}

/// Update a shared link's properties
#[utoipa::path(
    put,
    path = "/api/shares/{id}",
    params(("id" = String, Path, description = "Share ID")),
    request_body = UpdateShareDto,
    responses(
        (status = 200, description = "Share updated", body = crate::application::dtos::share_dto::ShareDto),
        (status = 404, description = "Share not found", body = crate::interfaces::errors::ApiErrorBody)
    ),
    tag = "shares"
)]
pub async fn update_shared_link(
    State(share_use_case): State<Arc<ShareService>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(dto): Json<UpdateShareDto>,
) -> impl IntoResponse {
    let id = match Uuid::parse_str(&id) {
        Ok(id) => id,
        Err(_) => return AppError::bad_request("Invalid UUID").into_response(),
    };
    match share_use_case
        .update_shared_link(id, auth_user.id, dto)
        .await
    {
        Ok(share) => (
            StatusCode::OK,
            Json(localize(&share_use_case, &headers, share)),
        )
            .into_response(),
        Err(err) => AppError::from(err).into_response(),
    }
}

/// Delete a shared link
#[utoipa::path(
    delete,
    path = "/api/shares/{id}",
    params(("id" = String, Path, description = "Share ID")),
    responses(
        (status = 204, description = "Share deleted"),
        (status = 404, description = "Share not found", body = crate::interfaces::errors::ApiErrorBody)
    ),
    tag = "shares"
)]
pub async fn delete_shared_link(
    State(share_use_case): State<Arc<ShareService>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let id = match Uuid::parse_str(&id) {
        Ok(id) => id,
        Err(_) => return AppError::bad_request("Invalid UUID").into_response(),
    };
    match share_use_case.delete_shared_link(id, auth_user.id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => AppError::from(err).into_response(),
    }
}

/// Access a shared item via its token
#[utoipa::path(
    get,
    path = "/api/s/{token}",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, body = crate::application::dtos::share_dto::ShareDto, description = "Shared item details"),
        (status = 401, description = "Password required", body = crate::interfaces::errors::ApiErrorBody),
        (status = 410, description = "Share expired", body = crate::interfaces::errors::ApiErrorBody)
    ),
    // Public — a public-link recipient has no account. The bearer of the
    // token in the path IS the credential; the 401 arm covers the
    // password-protected case.
    tag = "shares"
)]
pub async fn access_shared_item(
    State(share_use_case): State<Arc<ShareService>>,
    Path(token): Path<String>,
    req: axum::extract::Request,
) -> impl IntoResponse {
    // Honour an unlock cookie if one was issued by a prior `/verify` call.
    // Borrow the headers (`req.headers()`) instead of the `HeaderMap` extractor's
    // full clone to read the unlock cookie (benches/ROUND22.md §H1).
    let unlock_jwt = unlock_jwt_from_headers(req.headers(), &token);

    // The service resolves the token (tenant, tenant policy), counts the
    // landing once it resolved, and applies expiry and the password gate.
    let item = share_use_case
        .get_shared_link_with_unlock(&token, unlock_jwt.as_deref())
        .await;

    match item {
        Ok(item) => {
            let item = localize(&share_use_case, req.headers(), item);
            // Reaching `Ok` means the share is open to this caller: either it
            // has no password, or an unlock cookie satisfied it. That is
            // exactly the condition for handing over a ring, so the visitor of
            // a password-less share is session-bearing from the first request
            // with no extra round-trip.
            let mut response = (StatusCode::OK, Json(&item)).into_response();
            // An upload-only link earns no ring: it has no grant for one to
            // carry, and its visitor gets no session on the normal API.
            if item.upload.is_none() {
                attach_ring_cookie(&share_use_case, req.headers(), &item.id, &mut response);
            }
            response
        }
        Err(err) => {
            // Special handling for share access errors
            if err.kind == ErrorKind::AccessDenied {
                if err.message.contains("password") {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "error": "Password required",
                            "requiresPassword": true
                        })),
                    )
                        .into_response();
                }
                if err.message.contains("expired") {
                    return AppError::new(StatusCode::GONE, err.message, "Expired").into_response();
                }
            }
            AppError::from(err).into_response()
        }
    }
}

/// Verify password for a password-protected shared item
#[utoipa::path(
    post,
    path = "/api/s/{token}/verify",
    params(("token" = String, Path, description = "Share token")),
    responses(
        (status = 200, body = crate::application::dtos::share_dto::ShareDto, description = "Password verified, item details returned"),
        (status = 401, description = "Invalid password", body = crate::interfaces::errors::ApiErrorBody),
        (status = 410, description = "Share expired", body = crate::interfaces::errors::ApiErrorBody)
    ),
    // Public — redeems the share password for an anonymous recipient.
    tag = "shares"
)]
pub async fn verify_shared_item_password(
    State(share_use_case): State<Arc<ShareService>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    Json(req): Json<VerifyPasswordRequest>,
) -> impl IntoResponse {
    match share_use_case
        .unlock_with_password(&token, &req.password)
        .await
    {
        Ok((item, unlock)) => {
            let item = localize(&share_use_case, &headers, item);
            let mut response = match unlock {
                Some(jwt) => {
                    let cookie = share_unlock_cookie::build_set_cookie(
                        &token,
                        &jwt,
                        share_unlock_cookie::DEFAULT_TTL_SECS,
                    );
                    (StatusCode::OK, [(header::SET_COOKIE, cookie)], Json(&item)).into_response()
                }
                None => (StatusCode::OK, Json(&item)).into_response(),
            };
            if item.upload.is_none() {
                attach_ring_cookie(&share_use_case, &headers, &item.id, &mut response);
            }
            response
        }
        Err(err) => {
            if err.kind == ErrorKind::AccessDenied {
                if err.message.contains("expired") {
                    return AppError::new(StatusCode::GONE, err.message, "Expired").into_response();
                }
                if err.message.contains("password") {
                    return AppError::unauthorized("Invalid password").into_response();
                }
            }
            AppError::from(err).into_response()
        }
    }
}

/// The one response per drop refusal. Nothing here distinguishes the
/// reasons that share a variant, and none names a file, a folder or what
/// the folder holds.
fn drop_error_response(err: DropError) -> Response {
    match err {
        DropError::NotFound => AppError::not_found("Share not found").into_response(),
        DropError::Expired => {
            AppError::new(StatusCode::GONE, "Share has expired", "Expired").into_response()
        }
        DropError::PasswordRequired => (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "Password required",
                "requiresPassword": true
            })),
        )
            .into_response(),
        DropError::TooLarge { max_file_bytes } => AppError::payload_too_large(format!(
            "This link accepts files of up to {max_file_bytes} bytes"
        ))
        .into_response(),
        DropError::NoRoom => AppError::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "This link cannot accept the file: no room left",
            "QuotaExceeded",
        )
        .into_response(),
        DropError::BadName => AppError::bad_request("Invalid file name").into_response(),
        DropError::Internal(e) => {
            tracing::error!(error = %e, "upload through a public link failed");
            AppError::internal_error("Upload failed").into_response()
        }
    }
}

/// Upload one file through an upload-only link
///
/// `multipart/form-data` with one `file` part. The answer says the file
/// was received and how large it was, and nothing else: not the name it
/// was stored under, not an id. A name already taken in the folder is
/// renamed; nothing is ever overwritten.
#[utoipa::path(
    post,
    path = "/api/s/{token}/upload",
    params(("token" = String, Path, description = "Share token of an upload-only link")),
    request_body(content_type = "multipart/form-data", content = String, description = "One `file` part"),
    responses(
        (status = 201, body = DropReceiptDto, description = "File received"),
        (status = 400, description = "No file part, or a file name that cannot be stored", body = crate::interfaces::errors::ApiErrorBody),
        (status = 401, description = "The link has a password: POST /api/s/{token}/verify first", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No upload-only link with this token here", body = crate::interfaces::errors::ApiErrorBody),
        (status = 410, description = "Link expired", body = crate::interfaces::errors::ApiErrorBody),
        (status = 413, description = "File larger than the link accepts", body = crate::interfaces::errors::ApiErrorBody),
        (status = 429, description = "Too many uploads from this address through this link"),
        (status = 507, description = "No room: the link's caps or the storage quotas behind it", body = crate::interfaces::errors::ApiErrorBody),
    ),
    // Public: the token in the path is the capability.
    tag = "shares"
)]
pub async fn upload_to_drop(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    headers: HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let (Some(shares), Some(pool)) = (state.share_service.as_ref(), state.db_pool.as_ref()) else {
        return drop_error_response(DropError::NotFound);
    };
    let drops = ShareDropService::new(
        shares.clone(),
        Arc::new(ShareDropPgRepository::new(pool.clone())),
        state.authorization.clone(),
        state.storage_usage_service.clone(),
        state.applications.file_upload_service.clone(),
    );

    // Every refusal that does not depend on the bytes happens before any
    // of them is read.
    let unlock_jwt = unlock_jwt_from_headers(&headers, &token);
    let ticket = match drops.admit(&token, unlock_jwt.as_deref()).await {
        Ok(ticket) => ticket,
        Err(e) => return drop_error_response(e),
    };

    while let Some(field) = multipart.next_field().await.unwrap_or(None) {
        if field.name() != Some("file") {
            continue;
        }
        let Some(filename) = field.file_name().and_then(ShareDropService::clean_name) else {
            return drop_error_response(DropError::BadName);
        };
        let content_type = field
            .content_type()
            .unwrap_or("application/octet-stream")
            .to_string();

        // Same ingest as a member's upload (chunking, hashing, the
        // tenant's blob namespace), cut off at the link's cap.
        let dedup = &state.core.blob_handler;
        let cap = usize::try_from(ticket.max_file_bytes).unwrap_or(usize::MAX);
        let ingested = match upload_ingest::ingest_stream_to_cas(
            upload_ingest::multipart_field_stream(field),
            dedup,
            &filename,
            &content_type,
            cap,
            None,
        )
        .await
        {
            Ok(ingested) => ingested,
            Err(e) if e.status_code == StatusCode::PAYLOAD_TOO_LARGE => {
                return drop_error_response(drops.refuse_over_cap(&ticket));
            }
            Err(e) => {
                tracing::warn!(share_id = %ticket.share_id, error = %e.message, "drop ingest failed");
                return AppError::bad_request("Upload could not be read").into_response();
            }
        };

        if let Err(e) = drops.reserve(&ticket, ingested.size).await {
            upload_ingest::discard_ingested(dedup, &ingested).await;
            return drop_error_response(e);
        }
        return match drops
            .store(
                &ticket,
                filename,
                ingested.content_type.clone(),
                ingested.stored(),
            )
            .await
        {
            Ok(receipt) => (StatusCode::CREATED, Json(receipt)).into_response(),
            Err(e) => drop_error_response(e),
        };
    }

    AppError::bad_request("No file provided").into_response()
}
