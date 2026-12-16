use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
    response::Response,
};
use std::sync::Arc;
use uuid::Uuid;

use crate::application::ports::file_ports::FileRetrievalUseCase;
use crate::application::ports::resumable_upload_ports::StalePolicy;
use crate::common::di::AppState;
use crate::common::mime_detect::filename_from_path;
// Keeps the PROPFIND response well-formed if a chunk name or username
// ever contains a markup character. Was a private copy here; it and
// `avatar_handler`'s had drifted on the apostrophe (`&apos;` vs
// `&#39;`), so both now call the single escaper. The numeric form won —
// see `escape_markup` for why.
use crate::common::text::escape_markup as xml_escape;
use crate::interfaces::api::handlers::tus_handler::is_tus;
use crate::interfaces::api::handlers::webdav_handler::{
    enforce_native_lock, put_target, store_put,
};
use crate::interfaces::errors::AppError;
use crate::interfaces::nextcloud::tus_handler;
use crate::interfaces::nextcloud::webdav_handler::with_nc_write_headers;
use crate::interfaces::upload_ingest::{
    ingest_stream_to_cas, stream_body_to_path, stream_from_files,
};

/// Per-chunk quota gate (D4 / project_drive_quota_timing).
///
/// Pre-D4 the NC chunked path never declared a total size up front, so
/// quota only fired at the final MOVE — meaning a client could waste GB
/// of upload bandwidth before learning it was over. The drive is known
/// from the session's chroot and the user is on the session, so we can
/// gate at every wire moment now:
///
///   - MKCOL: refuse if either the drive or the user envelope is
///     already at quota (call with `additional = 0`).
///   - PUT  : refuse if `used + already_uploaded_for_session +
///     content-length` would breach either cap.
///     `already_uploaded_for_session` is the sum of chunk sizes the
///     session already holds on disk.
///   - MOVE : defence in depth via `file_upload_service`'s own gates.
///
/// Both checks run because the two caps cover different cases:
/// `check_drive_quota` is the per-drive `drives.quota_bytes` cap
/// (shared drives carry a value; personal drives are `NULL` and
/// short-circuit to OK). `check_storage_quota` is the user envelope
/// `users.storage_quota_bytes` that caps the SUM across the caller's
/// personal drives (shared-drive uploads short-circuit because the
/// envelope only sums personal drives — see
/// `project_user_envelope_quota_model`). Mirrors what every other
/// upload entry point (multipart, native chunked, delta, instant)
/// already does.
async fn refuse_if_over_quota(
    state: &AppState,
    user_id: Uuid,
    drive_id: Uuid,
    additional: u64,
) -> Result<(), AppError> {
    let Some(svc) = state.storage_usage_service.as_ref() else {
        // Quota tracking disabled in this config; MOVE-time gate
        // remains authoritative.
        return Ok(());
    };
    // Fused single round-trip (user envelope + drive cap) — this gate runs
    // on EVERY chunk PUT, and the serial pair cost two point reads per
    // chunk (benches/ROUND12.md §6). Verdict precedence unchanged.
    svc.check_upload_quotas(user_id, drive_id, additional)
        .await
        .map_err(AppError::from)
}

/// Sum of bytes already accepted into a chunked-upload session.
///
/// Reads the session directory once via `list_chunks` and totals every
/// chunk's on-disk size. O(N) stat calls per check, but N is the chunk
/// count (NC clients use 10 MB chunks by default — a 10 GB upload sits
/// around 1000 entries; PUT throughput dominates the cost). A
/// per-session counter file would amortise it to O(1) but adds a
/// separate write-and-sync path with its own crash semantics — defer
/// until profiling actually demands it.
async fn session_bytes_so_far(
    nc: &crate::common::di::NextcloudServices,
    username: &str,
    upload_id: &str,
) -> Result<u64, AppError> {
    // Warm path: O(1) in-RAM counter maintained by the PUT handler and
    // the service (seeded on MKCOL, dropped on cleanup/overwrite). The
    // directory walk below only runs cold (restart / eviction) — the old
    // shape ran it on EVERY chunk PUT: O(k) stats for chunk k, O(N²/2)
    // over the upload (benches/NC-CHUNK-GATE.md).
    if let Some(bytes) = nc.chunked_uploads.cached_session_bytes(username, upload_id) {
        return Ok(bytes);
    }
    let listing = nc
        .chunked_uploads
        .list_chunks(username, upload_id)
        .await
        .map_err(|e| AppError::internal_error(format!("Failed to list chunks: {}", e)))?;
    let Some(listing) = listing else {
        // Missing session — handler maps this elsewhere; treat as zero
        // here so the gate doesn't fire spuriously on the very first
        // chunk after MKCOL (race-tolerant).
        return Ok(0);
    };
    let total = listing.chunks.iter().map(|c| c.size).sum();
    nc.chunked_uploads
        .set_session_bytes(username, upload_id, total);
    Ok(total)
}

/// Dispatch Nextcloud chunked upload WebDAV requests.
///
/// Routes:
///   MKCOL    /remote.php/dav/uploads/{user}/{upload_id}             → create session
///   PUT      /remote.php/dav/uploads/{user}/{upload_id}/{chunk}     → store chunk
///   MOVE     /remote.php/dav/uploads/{user}/{upload_id}/.file       → assemble
///   DELETE   /remote.php/dav/uploads/{user}/{upload_id}             → abort
///   PROPFIND /remote.php/dav/uploads/{user}/{upload_id}             → list chunks (for resume)
pub async fn handle_nc_uploads(
    state: Arc<AppState>,
    req: Request<Body>,
    session: crate::interfaces::nextcloud::session::SharedNcSession,
    upload_id: String,
    rest: String, // chunk name or ".file" or empty
) -> Result<Response<Body>, AppError> {
    if upload_id == tus_handler::TUS_SEGMENT && is_tus(req.headers()) {
        return Ok(tus_handler::handle_upload(state, req, &session, &rest).await);
    }
    let method = req.method().clone();
    match method.as_str() {
        "MKCOL" => handle_mkcol(state, &session, &upload_id).await,
        "PUT" => handle_put_chunk(state, req, &session, &upload_id, &rest).await,
        "MOVE" => handle_assemble(state, req, &session, &upload_id).await,
        "DELETE" => handle_abort(state, &session, &upload_id).await,
        "PROPFIND" => handle_propfind_session(state, &session, &upload_id).await,
        _ => Ok(Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(Body::empty())
            .unwrap()),
    }
}

/// PROPFIND on an upload session — used by the NextCloud Android
/// client (and several mobile clients) to enumerate which chunks
/// are already uploaded before resuming an interrupted transfer.
/// Without this handler the client gets `405 METHOD_NOT_ALLOWED`
/// and falls back to either failing the upload or starting from
/// scratch — neither is acceptable on cellular / flaky links where
/// resume is the whole point of chunked upload.
///
/// Response shape: 207 Multi-Status with one `<d:response>` for the
/// session collection itself and one per chunk file. Properties
/// returned are the minimum the NC client reads: `resourcetype`,
/// `getcontentlength` (chunks only), and `getlastmodified` (so
/// clients can detect stale partial uploads). Depth is ignored —
/// we always return one level (the session + its direct chunks),
/// which matches NC server behaviour.
async fn handle_propfind_session(
    state: Arc<AppState>,
    session: &crate::interfaces::nextcloud::session::NcSession,
    upload_id: &str,
) -> Result<Response<Body>, AppError> {
    let user = &session.user;
    let nc = state
        .nextcloud
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Nextcloud services unavailable"))?;

    let listing = nc
        .chunked_uploads
        .list_chunks(&user.username, upload_id)
        .await
        .map_err(|e| AppError::internal_error(format!("Failed to list chunks: {}", e)))?
        .ok_or_else(|| AppError::not_found("Upload session not found"))?;

    // Href MUST use `session.raw_username` (composite `admin~<uuid>` on
    // non-home drives), NOT `user.username` (bare `admin`). The
    // `NcSession` extractor cross-checks the URL `{user}` segment
    // against `raw_username` and 403s on mismatch — a composite-cred
    // client that PROPFINDs, then MOVEs a chunk href back to us, would
    // otherwise 403 at the extractor before any handler runs. Same
    // fix shape as `trashbin_handler::handle_propfind` and
    // `handle_assemble`'s destination-URL parsing. Storage-side keying
    // stays on `user.username` — upload sessions are per-user, not
    // per-drive.
    // `write!` formats every element straight into a pre-sized `body`; the
    // old `push_str(&format!(…))` chain allocated a throwaway String per
    // element per chunk plus growth reallocations from `String::new()`, and
    // ran the chrono format interpreter per chunk (benches/ROUND11.md §4:
    // 2.3-2.6x, allocs 2582 → 772 on a 256-chunk session).
    use std::fmt::Write as _;

    /// `<d:getlastmodified>` via the stack renderer; chrono fallback for
    /// out-of-range timestamps (same shape as `nextcloud/webdav_handler`).
    /// RFC 2822 output contains no XML-special characters by construction.
    fn write_lastmodified(body: &mut String, secs: i64) {
        let mut buf = [0u8; 31];
        match crate::common::fmt::rfc2822_utc(&mut buf, secs) {
            Some(s) => {
                let _ = write!(body, "<d:getlastmodified>{}</d:getlastmodified>", s);
            }
            None => {
                let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
                    .unwrap_or_else(chrono::Utc::now)
                    .to_rfc2822();
                let _ = write!(
                    body,
                    "<d:getlastmodified>{}</d:getlastmodified>",
                    xml_escape(&dt)
                );
            }
        }
    }

    let mut body = String::with_capacity(256 + listing.chunks.len() * 256);
    body.push_str(r#"<?xml version="1.0" encoding="utf-8"?>"#);
    body.push_str(r#"<d:multistatus xmlns:d="DAV:">"#);

    // Session collection itself.
    body.push_str("<d:response>");
    let _ = write!(
        body,
        "<d:href>{}/remote.php/dav/uploads/{}/{}/</d:href>",
        crate::common::config::server_base_path(),
        xml_escape(&session.raw_username),
        xml_escape(upload_id)
    );
    body.push_str("<d:propstat><d:prop>");
    body.push_str("<d:resourcetype><d:collection/></d:resourcetype>");
    write_lastmodified(&mut body, listing.session_mtime as i64);
    body.push_str("</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>");
    body.push_str("</d:response>");

    // One entry per chunk file.
    for chunk in &listing.chunks {
        body.push_str("<d:response>");
        let _ = write!(
            body,
            "<d:href>{}/remote.php/dav/uploads/{}/{}/{}</d:href>",
            crate::common::config::server_base_path(),
            xml_escape(&session.raw_username),
            xml_escape(upload_id),
            xml_escape(&chunk.name)
        );
        body.push_str("<d:propstat><d:prop>");
        body.push_str("<d:resourcetype/>");
        let _ = write!(
            body,
            "<d:getcontentlength>{}</d:getcontentlength>",
            chunk.size
        );
        write_lastmodified(&mut body, chunk.mtime as i64);
        body.push_str("</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>");
        body.push_str("</d:response>");
    }

    body.push_str("</d:multistatus>");

    Ok(Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body))
        .unwrap())
}

/// MKCOL — create upload session directory.
///
/// Quota gate (D4): refuse 507 if the bound drive is already at quota,
/// before allocating the session directory. The chunked path doesn't
/// declare a total size up front — `additional = 0` so the gate only
/// fires when the drive is already exactly full (or beyond, after a
/// burst of concurrent writes). Subsequent PUTs run the proper
/// "used + session_so_far + chunk" projection.
async fn handle_mkcol(
    state: Arc<AppState>,
    session: &crate::interfaces::nextcloud::session::NcSession,
    upload_id: &str,
) -> Result<Response<Body>, AppError> {
    let user = &session.user;
    let nc = state
        .nextcloud
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Nextcloud services unavailable"))?;

    let chroot = session.require_chroot()?;
    refuse_if_over_quota(&state, user.id, chroot.drive_id, 0).await?;

    nc.chunked_uploads
        .create_session(&user.username, upload_id)
        .await
        .map_err(|e| AppError::internal_error(format!("Failed to create session: {}", e)))?;

    Ok(Response::builder()
        .status(StatusCode::CREATED)
        .body(Body::empty())
        .unwrap())
}

/// PUT — store a chunk.
///
/// Streams the request body straight to the chunk file with peak heap of
/// ~one HTTP frame, regardless of chunk size or the configured cap. The
/// `storage.chunk_max_bytes` config (env `OXICLOUD_CHUNK_MAX_BYTES`,
/// default 100 MB) bounds a single PUT — separate from `max_upload_size`
/// which governs whole-file uploads. Without this separation, a client
/// could submit a chunk up to the whole-file cap (10 GB default) and
/// monopolise server memory.
async fn handle_put_chunk(
    state: Arc<AppState>,
    req: Request<Body>,
    session: &crate::interfaces::nextcloud::session::NcSession,
    upload_id: &str,
    chunk_name: &str,
) -> Result<Response<Body>, AppError> {
    let user = &session.user;
    let nc = state
        .nextcloud
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Nextcloud services unavailable"))?;

    let chunk_name = chunk_name.trim_matches('/');
    if chunk_name.is_empty() {
        return Err(AppError::bad_request("Missing chunk name"));
    }

    // Per-chunk quota gate (D4): refuse 507 BEFORE accepting body
    // bytes when `drive.used_bytes + session_so_far + chunk_size`
    // would cross the drive cap. Closes the wasted-bandwidth wart
    // where over-quota clients only learned at MOVE.
    //
    // Without a Content-Length we can't project ahead — fall back to
    // the assemble-time check. NC desktop / Android / iOS clients
    // always send CL on PUT chunks (they read the chunk file into a
    // length-known body), so this branch is rare in practice.
    let chroot = session.require_chroot()?;
    if let Some(chunk_size) = content_length_from(&req) {
        let so_far = session_bytes_so_far(nc, &user.username, upload_id).await?;
        let projected = so_far.saturating_add(chunk_size);
        refuse_if_over_quota(&state, user.id, chroot.drive_id, projected).await?;
    }

    let chunk_path = nc
        .chunked_uploads
        .safe_chunk_path(&user.username, upload_id, chunk_name)
        .map_err(|e| AppError::bad_request(format!("Invalid chunk path: {}", e)))?;

    let max_chunk = state.core.config.storage.chunk_max_bytes;
    // No client-side integrity contract on the NC chunked surface — the
    // NC desktop client validates the assembled-file ETag against the
    // server-side `oc:checksums` after MOVE. So we skip per-chunk
    // hashing here (peak heap stays at ~one HTTP frame).
    //
    // Retry detection (a re-PUT makes the running session counter stale)
    // rides on the open itself now — `created_fresh` from the `create_new`
    // probe replaces the extra per-chunk `stat` this path used to issue.
    let streamed = match stream_body_to_path(req.into_body(), &chunk_path, max_chunk, None).await {
        Ok(streamed) => streamed,
        // A chunk for a session that was never opened, or is finished, is
        // the client's mistake: it was reported as a server error.
        Err(_)
            if !nc
                .chunked_uploads
                .session_exists(&user.username, upload_id)
                .await =>
        {
            return Err(AppError::not_found("Upload session not found"));
        }
        Err(e) => return Err(e),
    };
    if !streamed.created_fresh {
        nc.chunked_uploads
            .forget_session_bytes(&user.username, upload_id);
    } else {
        nc.chunked_uploads
            .bump_session_bytes(&user.username, upload_id, streamed.bytes_written);
    }

    Ok(Response::builder()
        .status(StatusCode::CREATED)
        .body(Body::empty())
        .unwrap())
}

/// Refuse to assemble a session that does not hold what the client says it
/// sent.
///
/// The client states the size of the whole file in `OC-Total-Length`. It
/// went unread, so a MOVE after a chunk that was refused or lost (507 on
/// the last one, say) stored the chunks that had arrived, as the complete
/// file, with a 201. NextCloud answers 400 here as well. The chunks stay:
/// the client can send the missing one and MOVE again.
///
/// A client that does not send the header, or sends no number in it, is
/// taken at its word, as NextCloud does, with one exception: a session
/// without a single chunk does not replace a file that has content
/// (`replaces_content`). Its only chunk was refused, and assembling nothing
/// would empty the file.
async fn require_all_chunks(
    nc: &crate::common::di::NextcloudServices,
    username: &str,
    upload_id: &str,
    headers: &HeaderMap,
    replaces_content: bool,
) -> Result<(), AppError> {
    // From the disk, not the running counter: this is the last look before
    // the bytes become a file.
    let listing = nc
        .chunked_uploads
        .list_chunks(username, upload_id)
        .await
        .map_err(|e| AppError::internal_error(format!("Failed to list chunks: {}", e)))?;
    let Some(listing) = listing else {
        tracing::info!(
            target: "audit",
            event = "upload.assembly_rejected",
            reason = "unknown_session",
            upload_id,
            "👮🏻‍♂️ chunked upload not assembled: no such upload session",
        );
        return Err(AppError::not_found("Upload session not found"));
    };
    let received: u64 = listing.chunks.iter().map(|c| c.size).sum();
    let declared = declared_total(headers);
    let Some((reason, message)) =
        incomplete(listing.chunks.len(), received, declared, replaces_content)
    else {
        return Ok(());
    };
    tracing::info!(
        target: "audit",
        event = "upload.assembly_rejected",
        reason,
        upload_id,
        declared,
        received,
        chunks = listing.chunks.len(),
        "👮🏻‍♂️ chunked upload not assembled: {message}",
    );
    Err(AppError::bad_request(message))
}

/// Why these chunks are not a whole file, if they are not: the audit
/// reason and the message.
fn incomplete(
    chunks: usize,
    received: u64,
    declared: Option<u64>,
    replaces_content: bool,
) -> Option<(&'static str, String)> {
    match declared {
        Some(declared) if declared != received => Some((
            "size_mismatch",
            format!("The chunks add up to {received} bytes, not the {declared} of OC-Total-Length"),
        )),
        None if chunks == 0 && replaces_content => Some((
            "no_chunks",
            "The upload session holds no chunks".to_string(),
        )),
        _ => None,
    }
}

/// The size of the whole file, as the client states it.
fn declared_total(headers: &HeaderMap) -> Option<u64> {
    headers.get("oc-total-length")?.to_str().ok()?.parse().ok()
}

/// MOVE — assemble chunks into final file.
///
/// The Destination header contains the final file path in the DAV files namespace.
async fn handle_assemble(
    state: Arc<AppState>,
    req: Request<Body>,
    session: &crate::interfaces::nextcloud::session::NcSession,
    upload_id: &str,
) -> Result<Response<Body>, AppError> {
    let user = &session.user;
    let nc = state
        .nextcloud
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Nextcloud services unavailable"))?;

    // Parse Destination header to determine final file path.
    let destination = req
        .headers()
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::bad_request("Missing Destination header"))?
        .to_string();

    // `X-OC-Mtime` is the client asserting the source file's POSIX mtime,
    // which lands in `content_modified_at` — see
    // `docs/architecture/dates.md` § Trust bounds. Shared with
    // `webdav_handler::handle_put`; the `"upload"` prefix preserves the
    // established `upload.mtime_rejected` event key, which aggregators
    // filter on. `user_id` is not passed explicitly — the request-scope
    // span already carries it.
    let oc_mtime = super::parse_client_mtime(req.headers(), "upload")?;

    // Strip the destination URL prefix using the SESSION's raw username
    // (`admin~<drive-uuid>` on non-home drives), NOT `user.username`
    // (bare `admin`). NC clients send `Destination: /remote.php/dav/files/
    // {raw_username}/…` — the URL user-segment mirrors the credential
    // they authenticated with. Passing bare `admin` here strips only
    // `admin/` from a `admin~<uuid>/…` destination, leaving the tilde
    // marker glued to the leading path segment; the write then targets
    // `<drive-root>/~<uuid>/…` and fails with a parent-folder lookup
    // error. Matches `webdav_handler::handle_move`'s call to
    // `extract_nc_subpath_from_dest(&destination, url_user)` where
    // `url_user = &session.raw_username` (webdav_handler.rs:1177).
    let dest_subpath = extract_files_subpath(&destination, &session.raw_username)
        .ok_or_else(|| AppError::bad_request("Invalid Destination URL"))?;

    let upload_service = &state.applications.file_upload_service;

    // Path-based lookups below scope by `drive_id`. The NC session's
    // chroot is always populated for path-scoped handlers (see
    // `NcSession::require_chroot`); the FolderDto carries `drive_id`
    // post-D0.
    let chroot = session.require_chroot()?;
    let drive_id = chroot.drive_id;

    // Route through `nc_to_internal_path(chroot, …)` so the write
    // lands under the caller's actual default-drive root (not the
    // literal "Personal" folder). Post-D3 chroot resolution puts the
    // correct FolderDto — including the drive's real root name — on
    // the NcSession; secondary drives with SQL-provisioned sibling
    // root names now work.
    let internal_path =
        crate::interfaces::nextcloud::webdav_handler::nc_to_internal_path(chroot, &dest_subpath)?;

    // ── Preconditions on the destination ─────────────────────────────
    // The client's `If-Match` names the destination's entity tag, and on a
    // MOVE that header would mean the source, so the NextCloud desktop
    // client sends it as `If: <destination> (["etag"])`. It went unread
    // here: a large file somebody else had just changed was overwritten
    // without a word, while the same save as a plain PUT got its 412.
    // Same evaluation, same locks and same compare-and-write as that PUT.
    let if_header = req.headers().get("If").and_then(|v| v.to_str().ok());
    let existing = state
        .applications
        .file_retrieval_service
        .get_file_by_path(&internal_path, drive_id)
        .await
        .ok();
    require_all_chunks(
        nc,
        &user.username,
        upload_id,
        req.headers(),
        existing.as_ref().is_some_and(|f| f.size > 0),
    )
    .await?;
    if let Some(resp) = enforce_native_lock(
        &state.webdav_lock_store,
        drive_id,
        if_header,
        &internal_path,
        existing.as_ref().map(|f| f.etag.as_str()),
    ) {
        return Ok(resp);
    }
    let Some(target) = put_target(None, if_header, existing.as_ref(), StalePolicy::Fail) else {
        return Err(AppError::precondition_failed("If — ETag mismatch"));
    };

    // Stream the chunk parts, in order, straight into the CDC chunk store —
    // no assembled temp file is ever written. Chunking (FastCDC), BLAKE3
    // hashing, dedup checks and MIME sniffing (magic bytes off the first
    // part) all happen in that single read pass. The parts stay on disk
    // until the session cleanup below, so a failed completion is retryable.
    let chunk_paths = nc
        .chunked_uploads
        .ordered_chunk_paths(&user.username, upload_id)
        .await
        .map_err(|e| AppError::internal_error(format!("Failed to list chunks: {}", e)))?;
    let filename = filename_from_path(&dest_subpath).to_string();
    let ingested = ingest_stream_to_cas(
        stream_from_files(chunk_paths),
        &state.core.blob_handler,
        &filename,
        "application/octet-stream",
        usize::MAX,
        None,
    )
    .await?;
    let content_type = ingested.content_type.clone();

    // AuthZ audit #12 (2026-07-12): the previous shape branched on
    // file existence — `update_file_streaming_with_perms` on the
    // overwrite path (correct), plain `upload_file_streaming` on
    // the create path (NO `authz.require`). Viewer/Commenter on a
    // shared drive could MKCOL → PUT chunks → MOVE and land a
    // brand-new file, skipping the `Create`-on-parent-folder gate.
    //
    // `update_file_streaming_with_perms` handles both branches
    // atomically: `Update` on the existing file OR `Create` on the
    // parent folder / drive root (per the service's own internal
    // fork). Funneling everything through the one method also
    // deletes the duplicated parent-folder lookup that used to
    // live here.
    //
    // AuthZ audit #2 (2026-07-12): route DomainError through
    // `AppError::from` so authz denials keep the graduated 403/404
    // shape instead of collapsing into 500.
    //
    // The service owns the reference from here on, errors included (#916).
    let (dto, _) = store_put(
        upload_service,
        target,
        &internal_path,
        drive_id,
        ingested.stored(),
        &content_type,
        oc_mtime,
        user.id,
        &user.username,
    )
    .await
    .map_err(AppError::from)?;
    // Cleanup session.
    let _ = nc.chunked_uploads.cleanup(&user.username, upload_id).await;

    Ok(with_nc_write_headers(
        Response::builder().status(StatusCode::CREATED),
        &dto,
        oc_mtime,
        Some(&nc.file_ids),
    )
    .await
    .body(Body::empty())
    .unwrap())
}

/// DELETE — abort an upload session.
async fn handle_abort(
    state: Arc<AppState>,
    session: &crate::interfaces::nextcloud::session::NcSession,
    upload_id: &str,
) -> Result<Response<Body>, AppError> {
    let user = &session.user;
    let nc = state
        .nextcloud
        .as_ref()
        .ok_or_else(|| AppError::internal_error("Nextcloud services unavailable"))?;

    nc.chunked_uploads
        .cleanup(&user.username, upload_id)
        .await
        .map_err(|e| AppError::internal_error(format!("Failed to abort upload: {}", e)))?;

    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap())
}

/// Read `Content-Length` off a request as a `u64`. Returns `None` if
/// the header is absent or malformed — the PUT-chunk quota gate
/// (`handle_put_chunk`) treats that as "skip the early gate, the
/// stream cap + MOVE-time check will still catch over-quota writes".
fn content_length_from(req: &Request<Body>) -> Option<u64> {
    req.headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
}

/// Extract the file subpath from a Destination header pointing to the files DAV namespace.
///
/// For full URLs the host is ignored — only the path component is used.
fn extract_files_subpath(dest: &str, username: &str) -> Option<String> {
    let prefix = format!(
        "{}/remote.php/dav/files/{}/",
        crate::common::config::server_base_path(),
        username
    );
    let path = if dest.starts_with("http://") || dest.starts_with("https://") {
        let after_scheme = dest.split_once("://")?.1;
        let path_start = after_scheme.find('/').unwrap_or(after_scheme.len());
        &after_scheme[path_start..]
    } else {
        dest
    };
    let decoded = urlencoding::decode(path).ok()?;
    let decoded = decoded.trim_end_matches('/');
    decoded
        .strip_prefix(prefix.trim_end_matches('/'))
        .map(|s| s.trim_start_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A MOVE after a refused chunk stored what had arrived as the whole
    /// file: 20 of 41 bytes, or an empty file when nothing had.
    #[test]
    fn only_a_whole_file_is_assembled() {
        let reason = |chunks, received, declared| {
            incomplete(chunks, received, declared, true).map(|(r, _)| r)
        };
        assert_eq!(reason(2, 41, Some(41)), None);
        assert_eq!(reason(1, 20, Some(41)), Some("size_mismatch"));
        assert_eq!(reason(3, 60, Some(41)), Some("size_mismatch"));
        assert_eq!(reason(0, 0, Some(41)), Some("size_mismatch"));
        // No header: the chunks are the only evidence.
        assert_eq!(reason(1, 20, None), None);
        assert_eq!(reason(0, 0, None), Some("no_chunks"));
        // An empty file that says so, and one that takes nothing away.
        assert_eq!(reason(0, 0, Some(0)), None);
        assert_eq!(incomplete(0, 0, None, false), None);
    }

    #[test]
    fn a_total_that_is_not_a_number_is_no_total() {
        let total = |v: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("OC-Total-Length", v.parse().unwrap());
            declared_total(&headers)
        };
        assert_eq!(total("41"), Some(41));
        assert_eq!(total("-1"), None);
        assert_eq!(total("41 bytes"), None);
        assert_eq!(declared_total(&HeaderMap::new()), None);
    }
}
