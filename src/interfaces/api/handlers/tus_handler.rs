//! tus 1.0.0 resumable uploads: the HTTP door.
//!
//! - `OPTIONS /api/uploads/tus`       what this server supports
//! - `POST    /api/uploads/tus`       create (optionally with first bytes)
//! - `HEAD    /api/uploads/tus/{id}`  the offset to resume from
//! - `PATCH   /api/uploads/tus/{id}`  append bytes at that offset
//! - `DELETE  /api/uploads/tus/{id}`  cancel
//!
//! Extensions: `creation`, `creation-with-upload`, `expiration`,
//! `termination`, `checksum`.
//!
//! This file speaks the protocol and nothing else. Who may do what, the
//! quotas and the conflict rules are in
//! `application/services/resumable_upload_service.rs`; the handlers pass
//! the authenticated caller in and turn the answer into headers.
//!
//! Design, status codes and headers: `docs/architecture/resumable-uploads.md`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use uuid::Uuid;

use crate::application::ports::chunked_upload_ports::ChecksumAlg;
use crate::application::ports::resumable_upload_ports::{
    NewUpload, ResumableError, StalePolicy, UploadRecord, UploadState, UploadTarget,
};
use crate::application::services::resumable_upload_service::{
    COMPLETION_HEARTBEAT_SECS, Completed, ResumableUploadService,
};
use crate::common::di::AppState;
use crate::common::tenant_context;
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::interfaces::api::handlers::file_handler::FileHandler;
use crate::interfaces::errors::AppError;
use crate::interfaces::middleware::auth::AuthUser;
use crate::interfaces::upload_ingest;

pub const TUS_VERSION: &str = "1.0.0";
pub const TUS_EXTENSIONS: &str = "creation,creation-with-upload,expiration,termination,checksum";
/// Where uploads are created, and the prefix of every upload URL.
pub const TUS_PATH: &str = "/api/uploads/tus";
const OFFSET_OCTET_STREAM: &str = "application/offset+octet-stream";
/// Longest `Upload-Metadata` header accepted.
const MAX_METADATA_BYTES: usize = 8 * 1024;
/// Status of a checksum mismatch (tus checksum extension).
const CHECKSUM_MISMATCH: u16 = 460;

const H_TUS_RESUMABLE: HeaderName = HeaderName::from_static("tus-resumable");
const H_TUS_VERSION: HeaderName = HeaderName::from_static("tus-version");
const H_TUS_EXTENSION: HeaderName = HeaderName::from_static("tus-extension");
const H_TUS_MAX_SIZE: HeaderName = HeaderName::from_static("tus-max-size");
const H_TUS_CHECKSUM_ALG: HeaderName = HeaderName::from_static("tus-checksum-algorithm");
const H_UPLOAD_OFFSET: HeaderName = HeaderName::from_static("upload-offset");
const H_UPLOAD_LENGTH: HeaderName = HeaderName::from_static("upload-length");
const H_UPLOAD_METADATA: HeaderName = HeaderName::from_static("upload-metadata");
const H_UPLOAD_EXPIRES: HeaderName = HeaderName::from_static("upload-expires");
const H_UPLOAD_CHECKSUM: HeaderName = HeaderName::from_static("upload-checksum");
const H_UPLOAD_DEFER_LENGTH: HeaderName = HeaderName::from_static("upload-defer-length");
/// Conflict rule for a create, on the retry of a refused completion.
pub const H_ON_CONFLICT: HeaderName = HeaderName::from_static("x-oxicloud-on-conflict");
/// Stale-update rule, same use.
pub const H_ON_STALE: HeaderName = HeaderName::from_static("x-oxicloud-on-stale");
const H_STATE: HeaderName = HeaderName::from_static("x-oxicloud-upload-state");
const H_FILE_ID: HeaderName = HeaderName::from_static("x-oxicloud-file-id");
const H_SAVE_KIND: HeaderName = HeaderName::from_static("x-oxicloud-save-kind");
const H_CONTENT_HASH: HeaderName = HeaderName::from_static("x-oxicloud-content-hash");
/// The file a completed upload became, under the name OpenCloud's
/// clients read it from. Same value as `X-OxiCloud-File-Id`.
const H_OC_FILE_ID: HeaderName = HeaderName::from_static("oc-fileid");

// ── responses ────────────────────────────────────────────────────────

/// Every tus response says which protocol version produced it.
fn tus(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(H_TUS_RESUMABLE, HeaderValue::from_static(TUS_VERSION));
    resp
}

fn set(resp: &mut Response, name: HeaderName, value: impl AsRef<str>) {
    if let Ok(v) = HeaderValue::from_str(value.as_ref()) {
        resp.headers_mut().insert(name, v);
    }
}

fn refuse(status: StatusCode, message: impl Into<String>, kind: &'static str) -> Response {
    tus(AppError::new(status, message, kind).into_response())
}

fn bad_request(message: impl Into<String>) -> Response {
    tus(AppError::bad_request(message).into_response())
}

pub(crate) fn tus_error(e: ResumableError) -> Response {
    match e {
        ResumableError::Domain(e) => tus(AppError::from(e).into_response()),
        ResumableError::OffsetMismatch { current } => {
            let mut resp = refuse(
                StatusCode::CONFLICT,
                "Upload-Offset does not match the upload's offset",
                "OffsetMismatch",
            );
            set(&mut resp, H_UPLOAD_OFFSET, current.to_string());
            resp
        }
        ResumableError::Expired => {
            refuse(StatusCode::GONE, "This upload has expired", "UploadExpired")
        }
        ResumableError::Completing => {
            let mut resp = refuse(
                StatusCode::LOCKED,
                "This upload is being completed by another request",
                "UploadCompleting",
            );
            set(&mut resp, header::RETRY_AFTER, "5");
            resp
        }
        ResumableError::TooLarge { max } => {
            let mut resp = refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("Upload-Length exceeds the maximum of {max} bytes"),
                "PayloadTooLarge",
            );
            set(&mut resp, H_TUS_MAX_SIZE, max.to_string());
            resp
        }
    }
}

/// RFC 7231 date, as the expiration extension requires.
fn http_date(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn state_headers(resp: &mut Response, record: &UploadRecord) {
    set(resp, H_UPLOAD_OFFSET, record.offset.to_string());
    set(resp, H_UPLOAD_EXPIRES, http_date(record.expires_at));
    set(resp, H_STATE, record.state.as_str());
    if let Some(file_id) = record.result_file_id {
        set(resp, H_FILE_ID, file_id.to_string());
    }
}

fn completed_headers(resp: &mut Response, done: &Completed) {
    set(resp, H_STATE, UploadState::Completed.as_str());
    set(resp, H_FILE_ID, &done.file.id);
    set(resp, H_SAVE_KIND, done.kind.as_str());
    set(resp, H_CONTENT_HASH, &done.file.content_hash);
    set(resp, H_OC_FILE_ID, &done.file.id);
    set(resp, header::ETAG, format!("\"{}\"", done.file.etag));
}

// ── request parsing ──────────────────────────────────────────────────

fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Version negotiation: every request but OPTIONS names the version it
/// speaks, and this server speaks exactly one.
#[allow(clippy::result_large_err)]
fn require_version(headers: &HeaderMap) -> Result<(), Response> {
    if header_str(headers, &H_TUS_RESUMABLE) == Some(TUS_VERSION) {
        return Ok(());
    }
    let mut resp = refuse(
        StatusCode::PRECONDITION_FAILED,
        format!("Tus-Resumable must be {TUS_VERSION}"),
        "UnsupportedTusVersion",
    );
    set(&mut resp, H_TUS_VERSION, TUS_VERSION);
    Err(resp)
}

#[allow(clippy::result_large_err)]
pub(crate) fn service(state: &AppState) -> Result<Arc<ResumableUploadService>, Response> {
    state
        .applications
        .resumable_upload_service
        .clone()
        .ok_or_else(|| {
            tus(AppError::not_implemented("Resumable uploads are not available").into_response())
        })
}

#[allow(clippy::result_large_err)]
pub(crate) fn parse_id(raw: &str) -> Result<Uuid, Response> {
    // Not a UUID = not an upload: the same answer as an unknown id.
    Uuid::parse_str(raw).map_err(|_| {
        tracing::info!(
            target: "audit",
            event = "tus.access_rejected",
            reason = "unknown_upload",
            "👮🏻‍♂️ resumable upload refused: malformed upload id",
        );
        tus(AppError::not_found(format!("Upload not found: {raw}")).into_response())
    })
}

/// `Upload-Metadata`: comma-separated `key base64(value)` pairs.
fn parse_metadata(raw: &str) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (key, value) = match pair.split_once(' ') {
            Some((k, v)) => (k, v.trim()),
            None => (pair, ""),
        };
        if key.is_empty() || !key.is_ascii() {
            return Err("Upload-Metadata: keys must be non-empty ASCII".to_string());
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(value))
            .map_err(|_| format!("Upload-Metadata: value of '{key}' is not base64"))?;
        let value = String::from_utf8(bytes)
            .map_err(|_| format!("Upload-Metadata: value of '{key}' is not UTF-8"))?;
        if out.insert(key.to_string(), value).is_some() {
            return Err(format!("Upload-Metadata: key '{key}' is repeated"));
        }
    }
    Ok(out)
}

/// A content hash as clients hold it: an ETag (quoted or not) or bare hex.
fn clean_hash(raw: &str) -> Option<String> {
    let h = raw.trim().trim_start_matches("W/").trim_matches('"').trim();
    (!h.is_empty() && h != "*").then(|| h.to_ascii_lowercase())
}

/// Where an upload goes when the URL says so instead of the metadata: a
/// creation POSTed to a WebDAV folder (`interfaces/nextcloud/tus_handler.rs`).
pub(crate) struct UploadPlace {
    pub target: UploadTarget,
    /// The content the client's `If-Match` named, as a full hash.
    pub base_hash: Option<String>,
    /// The upload's URL is this, `/`, and its id.
    pub url_prefix: String,
}

/// The `filename` a creation declares, if its metadata parses.
pub(crate) fn declared_filename(headers: &HeaderMap) -> Option<String> {
    let meta = parse_metadata(header_str(headers, &H_UPLOAD_METADATA)?).ok()?;
    meta.get("filename").or_else(|| meta.get("name")).cloned()
}

/// Whether a request speaks tus, on a URL that also answers WebDAV.
pub(crate) fn is_tus(headers: &HeaderMap) -> bool {
    headers.contains_key(&H_TUS_RESUMABLE)
}

#[allow(clippy::result_large_err)]
fn new_upload(
    headers: &HeaderMap,
    caller: &AuthUser,
    place: Option<&UploadPlace>,
) -> Result<NewUpload, Response> {
    if headers.contains_key(&H_UPLOAD_DEFER_LENGTH) {
        return Err(bad_request(
            "Upload-Defer-Length is not supported: send Upload-Length",
        ));
    }
    let Some(length) = header_str(headers, &H_UPLOAD_LENGTH).and_then(|v| v.parse::<u64>().ok())
    else {
        return Err(bad_request(
            "Upload-Length is required and must be a non-negative integer",
        ));
    };
    let raw = header_str(headers, &H_UPLOAD_METADATA).unwrap_or("");
    if raw.len() > MAX_METADATA_BYTES {
        return Err(bad_request(format!(
            "Upload-Metadata is longer than {MAX_METADATA_BYTES} bytes"
        )));
    }
    let meta = parse_metadata(raw).map_err(bad_request)?;
    let get = |keys: &[&str]| keys.iter().find_map(|k| meta.get(*k)).cloned();

    let uuid_of = |key: &str| -> Result<Option<Uuid>, Response> {
        match meta.get(key) {
            None => Ok(None),
            Some(v) => Uuid::parse_str(v)
                .map(Some)
                .map_err(|_| bad_request(format!("Upload-Metadata: {key} is not a UUID"))),
        }
    };
    let target = match (place, uuid_of("folder_id")?, uuid_of("file_id")?) {
        (Some(place), None, None) => place.target,
        (None, Some(folder), None) => UploadTarget::Folder(folder),
        (None, None, Some(file)) => UploadTarget::File(file),
        (Some(_), ..) => {
            return Err(bad_request(
                "Upload-Metadata: folder_id and file_id do not apply here, the URL names the folder",
            ));
        }
        _ => {
            return Err(bad_request(
                "Upload-Metadata: exactly one of folder_id (new file) or file_id (new version) is required",
            ));
        }
    };

    // Two spellings of the file's own modification time. Ours,
    // `source_modified_at`, is epoch MILLISECONDS like every other door;
    // `mtime` is what OpenCloud's clients send: Unix SECONDS, optionally
    // with a fraction.
    let asserted_millis = match (get(&["source_modified_at"]), get(&["mtime"])) {
        (Some(raw), _) if !raw.is_empty() => Some(raw.parse::<i64>().map_err(|_| {
            bad_request(
                "Upload-Metadata: source_modified_at must be an integer (epoch milliseconds)",
            )
        })?),
        (_, Some(raw)) if !raw.is_empty() => {
            Some(unix_seconds_to_millis(&raw).ok_or_else(|| {
                bad_request("Upload-Metadata: mtime must be Unix time in seconds")
            })?)
        }
        _ => None,
    };
    if let Some(declared) = get(&["checksum"]) {
        parse_declared_checksum(&declared).map_err(bad_request)?;
    }
    let source_modified_at = match asserted_millis {
        Some(millis) => Some(
            FileHandler::parse_source_mtime_millis(
                millis,
                caller.id,
                "upload.source_mtime_rejected",
            )
            .map_err(tus)?,
        ),
        _ => None,
    };
    let on_conflict = match get(&["on_conflict"]) {
        Some(v) => v.parse::<ConflictPolicy>().map_err(bad_request)?,
        // A taken name gets a new version unless the client says
        // otherwise: what OpenCloud does. (A `file_id` upload has no name
        // to collide; the service wants `fail` there.)
        None => match target {
            UploadTarget::Folder(_) => ConflictPolicy::Replace,
            UploadTarget::File(_) => ConflictPolicy::Fail,
        },
    };
    let on_stale = match get(&["on_stale"]) {
        Some(v) => v.parse::<StalePolicy>().map_err(bad_request)?,
        None => StalePolicy::Fail,
    };
    let base_hash = match place {
        Some(place) => place.base_hash.clone(),
        None => get(&["base_hash"])
            .as_deref()
            .and_then(clean_hash)
            .or_else(|| header_str(headers, &header::IF_MATCH).and_then(clean_hash)),
    };

    Ok(NewUpload {
        target,
        filename: get(&["filename", "name"]),
        mime_type: get(&["filetype", "type", "content_type", "mime_type"]),
        source_modified_at,
        on_conflict,
        base_hash,
        on_stale,
        metadata: raw.to_string(),
        length,
    })
}

/// `mtime` as OpenCloud's clients write it: Unix seconds, optionally with
/// a fraction (`1701708712` or `1701708712.123456789`).
fn unix_seconds_to_millis(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let (secs, frac) = raw.split_once('.').unwrap_or((raw, ""));
    let secs = secs.parse::<i64>().ok()?;
    if !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut millis: i64 = 0;
    for i in 0..3 {
        let digit = frac.as_bytes().get(i).map_or(0, |b| i64::from(b - b'0'));
        millis = millis * 10 + digit;
    }
    secs.checked_mul(1000)?.checked_add(millis)
}

/// The whole-file checksum a client declares in `Upload-Metadata`
/// (`checksum`), as OpenCloud's clients write it: `<algorithm> <hex>`,
/// e.g. `sha1 2fd4e1c6…`. The WebDAV spelling `SHA1:<hex>` is accepted
/// too. Verified when the upload completes.
fn parse_declared_checksum(raw: &str) -> Result<(ChecksumAlg, String), String> {
    let raw = raw.trim();
    let (alg, digest) = raw
        .split_once(' ')
        .or_else(|| raw.split_once(':'))
        .ok_or("Upload-Metadata: checksum must be '<algorithm> <hex digest>'")?;
    let alg = ChecksumAlg::parse_tus(&alg.trim().to_ascii_lowercase()).ok_or_else(|| {
        format!(
            "Upload-Metadata: unsupported checksum algorithm '{alg}' (supported: {})",
            ChecksumAlg::TUS_ALGORITHMS
        )
    })?;
    let digest = digest.trim().to_ascii_lowercase();
    if digest.len() != alg.hex_len() || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "Upload-Metadata: checksum is not a {} digest in hex",
            alg.as_str()
        ));
    }
    Ok((alg, digest))
}

/// The declared whole-file checksum of a stored upload, if it has one.
/// It was validated when the upload was created.
fn declared_checksum(record: &UploadRecord) -> Option<(ChecksumAlg, String)> {
    let meta = parse_metadata(&record.metadata).ok()?;
    parse_declared_checksum(meta.get("checksum")?).ok()
}

/// `Upload-Checksum: <algorithm> <base64 digest>` → algorithm and the
/// digest as lowercase hex.
#[allow(clippy::result_large_err)]
fn parse_checksum(headers: &HeaderMap) -> Result<Option<(ChecksumAlg, String)>, Response> {
    let Some(raw) = header_str(headers, &H_UPLOAD_CHECKSUM) else {
        return Ok(None);
    };
    let Some((alg, digest)) = raw.trim().split_once(' ') else {
        return Err(bad_request(
            "Upload-Checksum must be '<algorithm> <base64 digest>'",
        ));
    };
    let Some(alg) = ChecksumAlg::parse_tus(alg) else {
        let mut resp = bad_request(format!(
            "Unsupported checksum algorithm '{alg}' (supported: {})",
            ChecksumAlg::TUS_ALGORITHMS
        ));
        set(&mut resp, H_TUS_CHECKSUM_ALG, ChecksumAlg::TUS_ALGORITHMS);
        return Err(resp);
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(digest.trim()) else {
        return Err(bad_request("Upload-Checksum: digest is not base64"));
    };
    Ok(Some((alg, hex::encode(bytes))))
}

fn is_offset_octet_stream(headers: &HeaderMap) -> bool {
    header_str(headers, &header::CONTENT_TYPE)
        .map(|v| v.split(';').next().unwrap_or("").trim())
        .is_some_and(|v| v.eq_ignore_ascii_case(OFFSET_OCTET_STREAM))
}

// ── the two shared steps: append a body, complete an upload ──────────

/// Stream `body` as the next part of upload `id` and record it.
///
/// Bytes of a request that was cut off are KEPT (that is what makes the
/// upload resumable), unless the request carried a checksum: a digest of
/// the whole body cannot vouch for a piece of it.
async fn append(
    svc: &ResumableUploadService,
    caller: &AuthUser,
    id: Uuid,
    client_offset: u64,
    checksum: Option<(ChecksumAlg, String)>,
    body: axum::body::Body,
) -> Result<UploadRecord, Response> {
    let slot = svc
        .prepare_append(caller.id, id, client_offset)
        .await
        .map_err(tus_error)?;
    let max = usize::try_from(slot.remaining).unwrap_or(usize::MAX);
    let (streamed, interrupted) = match upload_ingest::stream_body_to_part(
        body,
        &slot.path,
        max,
        checksum.as_ref().map(|(alg, _)| *alg),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            // The file is already removed (over-length body or disk error).
            tracing::info!(
                target: "audit",
                event = "tus.append_rejected",
                reason = "body_rejected",
                caller_id = %caller.id,
                upload_id = %id,
                "👮🏻‍♂️ resumable upload: request body refused (longer than the upload has room for, or unwritable)",
            );
            return Err(tus(e.into_response()));
        }
    };

    if let Some((alg, expected)) = &checksum {
        let computed = streamed.checksum_hex.as_deref().unwrap_or("");
        if interrupted.is_some() || !computed.eq_ignore_ascii_case(expected) {
            svc.discard_append(&slot).await;
            tracing::info!(
                target: "audit",
                event = "tus.append_rejected",
                reason = if interrupted.is_some() { "checksum_unverifiable_body_cut_off" } else { "checksum_mismatch" },
                caller_id = %caller.id,
                upload_id = %id,
                algorithm = alg.as_str(),
                "👮🏻‍♂️ resumable upload: request body discarded, its checksum does not hold",
            );
            return Err(refuse(
                StatusCode::from_u16(CHECKSUM_MISMATCH).unwrap_or(StatusCode::BAD_REQUEST),
                "Upload-Checksum does not match the request body",
                "ChecksumMismatch",
            ));
        }
    }

    let record = svc
        .commit_append(&slot, streamed.bytes_written)
        .await
        .map_err(tus_error)?;
    if let Some(why) = interrupted {
        // The client is most likely gone; the offset it will read back
        // with HEAD already counts what arrived.
        return Err(bad_request(format!(
            "Request body ended early ({why}); {} bytes were kept",
            streamed.bytes_written
        )));
    }
    Ok(record)
}

/// Complete upload `id` if it is fully received. `Ok(None)` = nothing to
/// do.
///
/// Runs detached from the request: a client that hangs up while its last
/// bytes are being assembled must not leave the upload claimed and
/// unfinished.
async fn complete(
    state: &Arc<AppState>,
    svc: &Arc<ResumableUploadService>,
    caller: &AuthUser,
    id: Uuid,
) -> Result<Option<Completed>, Response> {
    let state = state.clone();
    let svc = svc.clone();
    let caller_id = caller.id;
    let actor = caller.username.clone();
    let task = tenant_context::spawn(async move {
        let Some(mut ticket) = svc
            .begin_completion(caller_id, id)
            .await
            .map_err(tus_error)?
        else {
            return Ok(None);
        };
        // The declared whole-file checksum is computed in the same pass
        // that stores the content: no second read of a large file.
        let declared = declared_checksum(&ticket.record);
        let tee = declared
            .as_ref()
            .map(|(alg, _)| upload_ingest::checksum_tee(*alg));
        let filename = ticket.record.filename.clone();
        let mime_type = ticket.record.mime_type.clone();
        let ingest = upload_ingest::ingest_stream_to_cas(
            upload_ingest::stream_from_files(ticket.part_paths.clone()),
            &state.core.blob_handler,
            &filename,
            &mime_type,
            usize::MAX,
            tee.clone(),
        );
        tokio::pin!(ingest);
        // Assembling takes time in proportion to the size: keep the claim
        // fresh meanwhile, so a client asking again gets 423 rather than
        // taking the claim over (`keep_claim`).
        let mut heartbeat =
            tokio::time::interval(std::time::Duration::from_secs(COMPLETION_HEARTBEAT_SECS));
        heartbeat.tick().await; // the first tick is immediate
        let ingested = loop {
            tokio::select! {
                done = &mut ingest => break done,
                _ = heartbeat.tick() => svc.keep_claim(&mut ticket).await,
            }
        };
        let ingested = match ingested {
            Ok(i) => i,
            Err(e) => {
                svc.abort_completion(&ticket).await;
                return Err(tus(e.into_response()));
            }
        };
        if let (Some((alg, expected)), Some(tee)) = (&declared, &tee) {
            let computed = upload_ingest::finalize_checksum_tee(tee).unwrap_or_default();
            if !computed.eq_ignore_ascii_case(expected) {
                svc.reject_completion_checksum(&ticket, ingested.stored(), alg.as_str())
                    .await;
                return Err(refuse(
                    StatusCode::from_u16(CHECKSUM_MISMATCH).unwrap_or(StatusCode::BAD_REQUEST),
                    "The uploaded content does not match the checksum declared in Upload-Metadata; the upload was discarded",
                    "ChecksumMismatch",
                ));
            }
        }
        svc.finish_completion(ticket, ingested.stored(), &actor)
            .await
            .map(Some)
            .map_err(tus_error)
    });
    match task.await {
        Ok(result) => result,
        Err(e) => Err(tus(AppError::internal_error(format!(
            "upload completion task failed: {e}"
        ))
        .into_response())),
    }
}

/// Apply `X-OxiCloud-On-Conflict` / `X-OxiCloud-On-Stale`, if sent.
async fn apply_policy_headers(
    svc: &ResumableUploadService,
    caller: &AuthUser,
    id: Uuid,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let on_conflict = header_str(headers, &H_ON_CONFLICT)
        .map(|v| v.parse::<ConflictPolicy>().map_err(bad_request))
        .transpose()?;
    let on_stale = header_str(headers, &H_ON_STALE)
        .map(|v| v.parse::<StalePolicy>().map_err(bad_request))
        .transpose()?;
    if on_conflict.is_none() && on_stale.is_none() {
        return Ok(());
    }
    svc.set_policies(caller.id, id, on_conflict, on_stale)
        .await
        .map_err(tus_error)
}

// ── handlers ─────────────────────────────────────────────────────────

/// What this server's tus endpoint supports.
#[utoipa::path(
    options,
    path = "/api/uploads/tus",
    description = "tus 1.0.0 discovery. Answers with `Tus-Version`, `Tus-Extension` \
(`creation,creation-with-upload,expiration,termination,checksum`), `Tus-Checksum-Algorithm` \
and, only when the operator set a cap, `Tus-Max-Size`. See docs/architecture/resumable-uploads.md.",
    responses((status = 204, description = "Capabilities, in headers")),
    tag = "uploads",
)]
pub async fn tus_options(State(state): State<Arc<AppState>>) -> Response {
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mut resp = tus(StatusCode::NO_CONTENT.into_response());
    set(&mut resp, H_TUS_VERSION, TUS_VERSION);
    set(&mut resp, H_TUS_EXTENSION, TUS_EXTENSIONS);
    // No cap = no header (tus: `Tus-Max-Size` MAY be sent). Only the
    // quotas bound an upload then.
    let max_size = svc.limits().max_size;
    if max_size > 0 {
        set(&mut resp, H_TUS_MAX_SIZE, max_size.to_string());
    }
    set(&mut resp, H_TUS_CHECKSUM_ALG, ChecksumAlg::TUS_ALGORITHMS);
    resp
}

/// Create a resumable upload.
#[utoipa::path(
    post,
    path = "/api/uploads/tus",
    description = "tus 1.0.0 creation (and creation-with-upload when the request has \
`Content-Type: application/offset+octet-stream` and a body). Headers: `Tus-Resumable: 1.0.0`, \
`Upload-Length`, `Upload-Metadata` with `filename` and `folder_id` (new file) or `file_id` \
(new version of a file), optional `filetype`, `source_modified_at` (epoch ms) or `mtime` \
(Unix seconds), `checksum` (`<algorithm> <hex>` of the whole file, verified at completion), \
`on_conflict` (`replace`, the default: a taken name gets a new version | `rename` | `fail`), \
`base_hash` and `on_stale` (`fail`|`conflicted_copy`). \
Answers 201 with `Location`, `Upload-Offset` and `Upload-Expires` (fixed at creation). A \
request that completes the upload also answers `ETag` and `OC-FileId`.",
    request_body(content_type = "application/offset+octet-stream", description = "Optional first bytes of the upload"),
    responses(
        (status = 201, description = "Upload created; its URL is in `Location`"),
        (status = 400, description = "Missing or malformed headers", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "Target folder or file not found or not writable by the caller", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "The name is taken and on_conflict is `fail`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 412, description = "Unsupported `Tus-Resumable`, or the file changed since `base_hash`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 413, description = "`Upload-Length` above `Tus-Max-Size` (only when the operator set a cap)", body = crate::interfaces::errors::ApiErrorBody),
        (status = 460, description = "`Upload-Checksum` does not match the body, or the completed content does not match the `checksum` in `Upload-Metadata`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 507, description = "Quota, or the budget for unfinished uploads, exceeded", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "uploads",
)]
pub async fn tus_create(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    headers: HeaderMap,
    request: Request,
) -> Response {
    create_upload(state, auth_user, headers, request, None).await
}

/// Creation, whichever door it came through. `place` is `None` for
/// `/api/uploads/tus`, where the metadata names the target.
pub(crate) async fn create_upload(
    state: Arc<AppState>,
    auth_user: AuthUser,
    headers: HeaderMap,
    request: Request,
    place: Option<UploadPlace>,
) -> Response {
    if let Err(r) = require_version(&headers) {
        return r;
    }
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let with_upload = is_offset_octet_stream(&headers);
    let checksum = match parse_checksum(&headers) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let new = match new_upload(&headers, &auth_user, place.as_ref()) {
        Ok(n) => n,
        Err(r) => return r,
    };
    // A folder that is the root of an external mount is not OxiCloud
    // storage: its content lives at the provider, and only the direct
    // upload door knows how to stream there. Refused here rather than
    // stored where the mount's listing would never show it. (Folders
    // INSIDE a mount have `ext:` ids, which are not UUIDs: 400 above.)
    if let UploadTarget::Folder(folder_id) = new.target
        && state.mount_router.is_mount_id(&folder_id.to_string())
    {
        tracing::info!(
            target: "audit",
            event = "tus.create_rejected",
            reason = "external_mount_target",
            caller_id = %auth_user.id,
            folder_id = %folder_id,
            "👮🏻‍♂️ resumable upload refused: the target folder is an external mount",
        );
        return bad_request("Resumable uploads into an external mount are not supported");
    }
    let mut record = match svc.create(auth_user.id, new).await {
        Ok(r) => r,
        Err(e) => return tus_error(e),
    };
    let id = record.id;

    // The upload exists from here on: a failure below is reported, but
    // `Location` is still sent so the client can resume or cancel.
    let mut failure = None;
    if with_upload && record.length > 0 {
        match append(&svc, &auth_user, id, 0, checksum, request.into_body()).await {
            Ok(r) => record = r,
            Err(r) => failure = Some(r),
        }
    }
    let mut done = None;
    if failure.is_none() && record.is_fully_received() {
        match complete(&state, &svc, &auth_user, id).await {
            Ok(d) => done = d,
            Err(r) => failure = Some(r),
        }
    }

    let prefix = place.as_ref().map_or(TUS_PATH, |p| p.url_prefix.as_str());
    let location = format!("{prefix}/{id}");
    let mut resp = match failure {
        Some(r) => r,
        None => tus(StatusCode::CREATED.into_response()),
    };
    set(&mut resp, header::LOCATION, &location);
    state_headers(&mut resp, &record);
    if let Some(done) = &done {
        completed_headers(&mut resp, done);
    }
    resp
}

/// Where to resume a resumable upload.
#[utoipa::path(
    head,
    path = "/api/uploads/tus/{id}",
    description = "tus 1.0.0 offset query. Answers with `Upload-Offset` (bytes durably stored), \
`Upload-Length`, `Upload-Metadata` and `Upload-Expires`. Only the creator, in the tenant the \
upload was created in, gets anything but 404.",
    params(("id" = String, Path, description = "Upload id")),
    responses(
        (status = 200, description = "Offset, in headers"),
        (status = 404, description = "No such upload for this caller"),
        (status = 410, description = "The upload has expired"),
        (status = 412, description = "Unsupported `Tus-Resumable`"),
    ),
    tag = "uploads",
)]
pub async fn tus_head(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_version(&headers) {
        return r;
    }
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    let mut record = match svc.status(auth_user.id, id).await {
        Ok(r) => r,
        Err(e) => return tus_error(e),
    };
    // Every byte arrived but the file was never written (the completing
    // request died): finish now. A refusal (409/412/507) is not this
    // request's failure; the offset is still the answer, and the client
    // learns the reason from the PATCH it sends next.
    let mut done = None;
    if record.state == UploadState::Active
        && record.is_fully_received()
        && let Ok(d) = complete(&state, &svc, &auth_user, id).await
    {
        done = d;
        if let Ok(r) = svc.status(auth_user.id, id).await {
            record = r;
        }
    }
    let mut resp = tus(StatusCode::OK.into_response());
    state_headers(&mut resp, &record);
    set(&mut resp, H_UPLOAD_LENGTH, record.length.to_string());
    if !record.metadata.is_empty() {
        set(&mut resp, H_UPLOAD_METADATA, &record.metadata);
    }
    set(&mut resp, header::CACHE_CONTROL, "no-store");
    if let Some(done) = &done {
        completed_headers(&mut resp, done);
    }
    resp
}

/// Append bytes to a resumable upload.
#[utoipa::path(
    patch,
    path = "/api/uploads/tus/{id}",
    description = "tus 1.0.0 append. `Content-Type: application/offset+octet-stream`, \
`Upload-Offset` equal to the upload's current offset, optional `Upload-Checksum: <alg> <base64>` \
(sha1, sha256, md5, blake3). The request that delivers the last byte stores the file and answers \
with `X-OxiCloud-File-Id`. A completion refused with 409/412/507 keeps the bytes: retry with an \
empty PATCH, optionally with `X-OxiCloud-On-Conflict` or `X-OxiCloud-On-Stale`.",
    params(("id" = String, Path, description = "Upload id")),
    request_body(content_type = "application/offset+octet-stream", description = "The next bytes of the upload"),
    responses(
        (status = 204, description = "Bytes stored; new offset in `Upload-Offset`"),
        (status = 400, description = "Malformed request, or the body ended early", body = crate::interfaces::errors::ApiErrorBody),
        (status = 404, description = "No such upload for this caller", body = crate::interfaces::errors::ApiErrorBody),
        (status = 409, description = "`Upload-Offset` mismatch, or the name is taken at completion", body = crate::interfaces::errors::ApiErrorBody),
        (status = 410, description = "The upload has expired", body = crate::interfaces::errors::ApiErrorBody),
        (status = 412, description = "Unsupported `Tus-Resumable`, or the file changed since `base_hash`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 413, description = "More bytes than the upload has room for", body = crate::interfaces::errors::ApiErrorBody),
        (status = 415, description = "Wrong `Content-Type`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 423, description = "Another request is completing this upload", body = crate::interfaces::errors::ApiErrorBody),
        (status = 460, description = "`Upload-Checksum` does not match the body", body = crate::interfaces::errors::ApiErrorBody),
        (status = 507, description = "Quota exceeded at completion", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "uploads",
)]
pub async fn tus_patch(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if let Err(r) = require_version(&headers) {
        return r;
    }
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    if !is_offset_octet_stream(&headers) {
        return tus(AppError::unsupported_media_type(format!(
            "Content-Type must be {OFFSET_OCTET_STREAM}"
        ))
        .into_response());
    }
    let Some(client_offset) =
        header_str(&headers, &H_UPLOAD_OFFSET).and_then(|v| v.parse::<u64>().ok())
    else {
        return bad_request("Upload-Offset is required and must be a non-negative integer");
    };
    let checksum = match parse_checksum(&headers) {
        Ok(c) => c,
        Err(r) => return r,
    };

    let mut record = match svc.status(auth_user.id, id).await {
        Ok(r) => r,
        Err(e) => return tus_error(e),
    };
    if client_offset != record.offset {
        return tus_error(ResumableError::OffsetMismatch {
            current: record.offset,
        });
    }
    if record.state == UploadState::Completing {
        return tus_error(ResumableError::Completing);
    }
    if record.state == UploadState::Active {
        if let Err(r) = apply_policy_headers(&svc, &auth_user, id, &headers).await {
            return r;
        }
        if !record.is_fully_received() {
            record = match append(
                &svc,
                &auth_user,
                id,
                client_offset,
                checksum,
                request.into_body(),
            )
            .await
            {
                Ok(r) => r,
                Err(r) => return r,
            };
        }
    }

    let mut done = None;
    if record.state == UploadState::Active && record.is_fully_received() {
        match complete(&state, &svc, &auth_user, id).await {
            Ok(d) => done = d,
            Err(mut r) => {
                // The bytes are all here; only the save was refused.
                set(&mut r, H_UPLOAD_OFFSET, record.offset.to_string());
                return r;
            }
        }
        if let Ok(r) = svc.status(auth_user.id, id).await {
            record = r;
        }
    }
    let mut resp = tus(StatusCode::NO_CONTENT.into_response());
    state_headers(&mut resp, &record);
    if let Some(done) = &done {
        completed_headers(&mut resp, done);
    }
    resp
}

/// Cancel a resumable upload and free its bytes.
#[utoipa::path(
    delete,
    path = "/api/uploads/tus/{id}",
    description = "tus 1.0.0 termination. Removes the upload and its partial bytes. A completed \
upload's FILE is not touched: delete that through the files API.",
    params(("id" = String, Path, description = "Upload id")),
    responses(
        (status = 204, description = "Upload removed"),
        (status = 404, description = "No such upload for this caller", body = crate::interfaces::errors::ApiErrorBody),
        (status = 412, description = "Unsupported `Tus-Resumable`", body = crate::interfaces::errors::ApiErrorBody),
        (status = 423, description = "The upload is being completed right now", body = crate::interfaces::errors::ApiErrorBody),
    ),
    tag = "uploads",
)]
pub async fn tus_delete(
    State(state): State<Arc<AppState>>,
    auth_user: AuthUser,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = require_version(&headers) {
        return r;
    }
    let svc = match service(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let id = match parse_id(&id) {
        Ok(i) => i,
        Err(r) => return r,
    };
    match svc.terminate(auth_user.id, id).await {
        Ok(()) => tus(StatusCode::NO_CONTENT.into_response()),
        Err(e) => tus_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn metadata_pairs_are_decoded() {
        let raw = format!("filename {},folder_id {}, empty", b64("a b.txt"), b64("x"));
        let m = parse_metadata(&raw).unwrap();
        assert_eq!(m["filename"], "a b.txt");
        assert_eq!(m["folder_id"], "x");
        assert_eq!(m["empty"], "");
    }

    #[test]
    fn metadata_that_is_not_base64_or_repeats_a_key_is_refused() {
        assert!(parse_metadata("filename !!!").is_err());
        let twice = format!("a {},a {}", b64("1"), b64("2"));
        assert!(parse_metadata(&twice).is_err());
    }

    #[test]
    fn checksum_header_becomes_hex() {
        let mut h = HeaderMap::new();
        // sha1("hello")
        h.insert(
            H_UPLOAD_CHECKSUM,
            HeaderValue::from_static("sha1 qvTGHdzF6KLavt4PO0gs2a6pQ00="),
        );
        let (alg, hex) = parse_checksum(&h).unwrap().unwrap();
        assert_eq!(alg, ChecksumAlg::Sha1);
        assert_eq!(hex, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");

        h.insert(H_UPLOAD_CHECKSUM, HeaderValue::from_static("crc32 AAAA"));
        assert!(parse_checksum(&h).is_err());
    }

    #[test]
    fn adler32_is_a_tus_checksum_algorithm() {
        let mut h = HeaderMap::new();
        // adler32("hello world") = 0x1a0b045d
        h.insert(
            H_UPLOAD_CHECKSUM,
            format!(
                "adler32 {}",
                base64::engine::general_purpose::STANDARD.encode([0x1a, 0x0b, 0x04, 0x5d])
            )
            .parse()
            .unwrap(),
        );
        let (alg, hex) = parse_checksum(&h).unwrap().unwrap();
        assert_eq!(alg, ChecksumAlg::Adler32);
        assert_eq!(hex, "1a0b045d");
        assert!(
            ChecksumAlg::TUS_ALGORITHMS
                .split(',')
                .any(|a| a == "adler32")
        );
    }

    /// OpenCloud's clients send `mtime` in Unix seconds; ours send
    /// `source_modified_at` in milliseconds. Reading `mtime` as
    /// milliseconds (what this door did at first) dates every file to
    /// January 1970.
    #[test]
    fn mtime_is_unix_seconds_with_an_optional_fraction() {
        assert_eq!(
            unix_seconds_to_millis("1701708712"),
            Some(1_701_708_712_000)
        );
        assert_eq!(
            unix_seconds_to_millis("1701708712.123456789"),
            Some(1_701_708_712_123)
        );
        assert_eq!(
            unix_seconds_to_millis("1701708712.5"),
            Some(1_701_708_712_500)
        );
        assert_eq!(unix_seconds_to_millis("yesterday"), None);
        assert_eq!(unix_seconds_to_millis("12.x"), None);
    }

    #[test]
    fn a_declared_checksum_is_algorithm_and_hex() {
        let sha1 = "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed";
        assert_eq!(
            parse_declared_checksum(&format!("sha1 {sha1}")).unwrap(),
            (ChecksumAlg::Sha1, sha1.to_string())
        );
        // The WebDAV spelling, upper case.
        assert_eq!(
            parse_declared_checksum(&format!("SHA1:{}", sha1.to_uppercase())).unwrap(),
            (ChecksumAlg::Sha1, sha1.to_string())
        );
        assert_eq!(
            parse_declared_checksum("adler32 1a0b045d").unwrap(),
            (ChecksumAlg::Adler32, "1a0b045d".to_string())
        );
        assert!(parse_declared_checksum("sha1 abc").is_err());
        assert!(parse_declared_checksum("crc32 1a0b045d").is_err());
        assert!(parse_declared_checksum(sha1).is_err());
    }

    #[test]
    fn version_other_than_1_0_0_is_412_with_the_supported_one() {
        let mut h = HeaderMap::new();
        h.insert(H_TUS_RESUMABLE, HeaderValue::from_static("0.2.2"));
        let resp = require_version(&h).unwrap_err();
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(resp.headers()[H_TUS_VERSION], TUS_VERSION);
        assert!(require_version(&HeaderMap::new()).is_err());
    }

    #[test]
    fn hashes_are_taken_from_etags() {
        assert_eq!(clean_hash("\"ABC\"").as_deref(), Some("abc"));
        assert_eq!(clean_hash("W/\"abc\"").as_deref(), Some("abc"));
        assert_eq!(clean_hash("*"), None);
    }
}
