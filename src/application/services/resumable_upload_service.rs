//! Resumable uploads (tus 1.0.0): the rules.
//!
//! The HTTP door (`interfaces/api/handlers/tus_handler.rs`) speaks the
//! protocol; this service decides. Everything a caller may or may not do
//! with an upload is decided here:
//!
//! - **Create** needs write permission on the target (`Create` on the
//!   folder, or `Update` on the file for a new version) and room in the
//!   user, drive and tenant quotas for the declared length.
//! - **Every later call** (status, append, terminate) is for the creator
//!   only. Anyone else, another user or another tenant, gets the *same*
//!   not-found an unknown id gets, and an audit line says which it was.
//! - **Completion** runs the permission and quota checks again (a grant
//!   may have been revoked while the bytes travelled) and stores the
//!   content through [`FileUploadService`], the write path of every
//!   other upload door, with the conflict rules that service defines.
//!
//! State lives in `storage.resumable_uploads` (tenant-scoped by row-level
//! security) and moves only by conditional `UPDATE`; see the repository.
//! Bytes live in the tenant's part directory; see `ResumablePartStore`.
//!
//! Design: `docs/architecture/resumable-uploads.md`.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::ports::authorization_ports::{AdminCallerPort, AuthorizationEngine};
use crate::application::ports::file_ports::StoredBlob;
use crate::application::ports::resumable_upload_ports::{
    CompletionTicket, NewUpload, PartSlot, ResumableError, ResumableLimits, SaveKind, StalePolicy,
    UploadRecord, UploadState, UploadTarget,
};
use crate::application::ports::storage_ports::FileReadPort;
use crate::application::services::file_upload_service::FileUploadService;
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::DEFAULT_TENANT_ID;
use crate::domain::errors::ErrorKind;
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::infrastructure::repositories::pg::FileBlobReadRepository;
use crate::infrastructure::repositories::pg::resumable_upload_pg_repository::{
    CreateOutcome, InsertUpload, ResumableUploadPgRepository,
};
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use crate::infrastructure::services::resumable_upload_parts::ResumablePartStore;

/// A completion claim older than this belongs to a request that died.
///
/// Assembling an upload takes time in proportion to its size, and there
/// is no size cap, so a live completion keeps its claim fresh while it
/// works (`keep_claim`, every [`COMPLETION_HEARTBEAT_SECS`]) and renews
/// it once more right before it writes (`renew_claim`). A takeover can
/// therefore only happen to a request that really died, or race the
/// short database write, whose loser is told so and writes nothing.
pub const COMPLETION_STALE_SECS: u64 = 15 * 60;

/// How often a running completion renews its claim. Far below
/// [`COMPLETION_STALE_SECS`], so several renewals may fail (a database
/// hiccup) before the claim looks dead.
pub const COMPLETION_HEARTBEAT_SECS: u64 = 60;

/// Most parts (accepted PATCH requests) one upload may consist of. Every
/// part is a file and an array element; a client that sends a byte per
/// request must not be able to grow either without bound.
///
/// This is the one bound on a resumable upload's SIZE that is not a
/// quota: 100,000 parts is 1 TB at the 10 MB pieces OpenCloud clients
/// send (their `max_chunk_size`), and a row's two arrays stay under
/// ~5 MB in the worst case. A larger upload needs larger pieces.
pub const MAX_PARTS: usize = 100_000;

/// Rows per page when an administrator clears expired uploads.
const ADMIN_CLEAR_PAGE: i64 = 200;

/// What `clear_expired_with_perms` did.
#[derive(Debug, Default, Clone, Copy)]
pub struct ExpiredCleared {
    /// Expired uploads removed (bytes and row).
    pub removed: u64,
    /// Expired uploads whose bytes could not be removed; their rows are
    /// kept, and the cleanup job will pause on them.
    pub failed: u64,
}

/// How a completion ended.
#[derive(Debug)]
pub struct Completed {
    pub file: FileDto,
    pub kind: SaveKind,
}

pub struct ResumableUploadService {
    repo: Arc<ResumableUploadPgRepository>,
    parts: Arc<ResumablePartStore>,
    uploads: Arc<FileUploadService>,
    file_read: Arc<FileBlobReadRepository>,
    authz: Arc<PgAclEngine>,
    quota: Option<Arc<StorageUsageService>>,
    limits: ResumableLimits,
}

impl ResumableUploadService {
    pub fn new(
        repo: Arc<ResumableUploadPgRepository>,
        parts: Arc<ResumablePartStore>,
        uploads: Arc<FileUploadService>,
        file_read: Arc<FileBlobReadRepository>,
        authz: Arc<PgAclEngine>,
        quota: Option<Arc<StorageUsageService>>,
        limits: ResumableLimits,
    ) -> Self {
        Self {
            repo,
            parts,
            uploads,
            file_read,
            authz,
            quota,
            limits,
        }
    }

    pub fn limits(&self) -> ResumableLimits {
        self.limits
    }

    fn tenant_for_audit() -> String {
        tenant_context::current()
            .unwrap_or(DEFAULT_TENANT_ID)
            .to_string()
    }

    /// The base name of a client-supplied file name (no directories).
    pub(crate) fn base_name(raw: &str) -> Result<String, DomainError> {
        let base = raw
            .rsplit('/')
            .next()
            .unwrap_or(raw)
            .rsplit('\\')
            .next()
            .unwrap_or(raw)
            .trim();
        if base.is_empty() || base == "." || base == ".." {
            return Err(DomainError::validation_error(
                "Upload-Metadata: filename must not be empty",
            ));
        }
        if base.chars().any(char::is_control) {
            return Err(DomainError::validation_error(
                "Upload-Metadata: filename contains control characters",
            ));
        }
        Ok(base.to_string())
    }

    // ── create ───────────────────────────────────────────────────────

    /// Start an upload. Nothing is stored until every check has passed.
    pub async fn create(
        &self,
        caller_id: Uuid,
        new: NewUpload,
    ) -> Result<UploadRecord, ResumableError> {
        if self.limits.max_size > 0 && new.length > self.limits.max_size {
            tracing::info!(
                target: "audit",
                event = "tus.create_rejected",
                reason = "above_max_size",
                caller_id = %caller_id,
                length = new.length,
                max = self.limits.max_size,
                "👮🏻‍♂️ resumable upload refused: declared length above the maximum",
            );
            return Err(ResumableError::TooLarge {
                max: self.limits.max_size,
            });
        }

        let (filename, mime_type) = match new.target {
            UploadTarget::Folder(folder_id) => {
                let Some(raw) = new.filename.as_deref() else {
                    return Err(DomainError::validation_error(
                        "Upload-Metadata: filename is required with folder_id",
                    )
                    .into());
                };
                let filename = Self::base_name(raw)?;
                if new.base_hash.is_some() || new.on_stale != StalePolicy::Fail {
                    return Err(DomainError::validation_error(
                        "Upload-Metadata: base_hash and on_stale apply to file_id uploads only",
                    )
                    .into());
                }
                self.authz
                    .require(
                        Subject::User(caller_id),
                        Permission::Create,
                        Resource::Folder(folder_id),
                    )
                    .await?;
                // A name that is already taken is refused now, not after
                // the client has sent every byte. Completion decides
                // again: the folder may change in between.
                let holder = self
                    .uploads
                    .find_file_id_by_name(&folder_id.to_string(), &filename)
                    .await?;
                let mut replaces = None;
                match (new.on_conflict, holder) {
                    (ConflictPolicy::Fail, Some(existing)) => {
                        tracing::info!(
                            target: "audit",
                            event = "tus.create_rejected",
                            reason = "name_taken",
                            caller_id = %caller_id,
                            folder_id = %folder_id,
                            file_id = %existing,
                            "👮🏻‍♂️ resumable upload refused: the name is taken (on_conflict=fail)",
                        );
                        return Err(DomainError::already_exists("File", filename).into());
                    }
                    (ConflictPolicy::Replace, Some(existing)) => {
                        let existing = Uuid::parse_str(&existing).map_err(|_| {
                            DomainError::internal_error("ResumableUpload", "invalid file id")
                        })?;
                        self.authz
                            .require(
                                Subject::User(caller_id),
                                Permission::Update,
                                Resource::File(existing),
                            )
                            .await?;
                        replaces = Some(existing);
                    }
                    _ => {}
                }
                match replaces {
                    Some(existing) => {
                        self.check_growth_quota(caller_id, existing, new.length)
                            .await?
                    }
                    None => self.check_quota(caller_id, folder_id, new.length).await?,
                }
                let mime = new
                    .mime_type
                    .clone()
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                (filename, mime)
            }
            UploadTarget::File(file_id) => {
                if new.on_conflict != ConflictPolicy::Fail {
                    return Err(DomainError::validation_error(
                        "Upload-Metadata: on_conflict applies to folder_id uploads only",
                    )
                    .into());
                }
                self.authz
                    .require(
                        Subject::User(caller_id),
                        Permission::Update,
                        Resource::File(file_id),
                    )
                    .await?;
                let file = self.file_read.get_file(&file_id.to_string()).await?;
                if let Some(base) = new.base_hash.as_deref()
                    && base != file.content_hash()
                    && new.on_stale == StalePolicy::Fail
                {
                    tracing::info!(
                        target: "audit",
                        event = "tus.create_rejected",
                        reason = "base_version_changed",
                        caller_id = %caller_id,
                        file_id = %file_id,
                        "👮🏻‍♂️ resumable upload refused: the file changed since the client read it",
                    );
                    return Err(DomainError::precondition_failed(
                        "File",
                        "the file has changed since the version this upload is based on",
                    )
                    .into());
                }
                self.check_growth_quota(caller_id, file_id, new.length)
                    .await?;
                (file.name().to_string(), file.mime_type().to_string())
            }
        };

        let outcome = self
            .repo
            .create(InsertUpload {
                user_id: caller_id,
                target: new.target,
                filename: &filename,
                mime_type: &mime_type,
                source_modified_at: new.source_modified_at,
                on_conflict: new.on_conflict,
                base_hash: new.base_hash.as_deref(),
                on_stale: new.on_stale,
                metadata: &new.metadata,
                length: new.length,
                ttl_secs: self.limits.ttl_secs,
                max_inflight_bytes_per_user: self.limits.max_inflight_bytes_per_user,
                max_inflight_bytes_per_tenant: self.limits.max_inflight_bytes_per_tenant,
            })
            .await?;
        match outcome {
            CreateOutcome::Created(record) => Ok(*record),
            CreateOutcome::UserBudgetExceeded { reserved } => {
                tracing::info!(
                    target: "audit",
                    event = "tus.create_rejected",
                    reason = "user_inflight_budget_exceeded",
                    caller_id = %caller_id,
                    length = new.length,
                    reserved = reserved,
                    budget = self.limits.max_inflight_bytes_per_user,
                    "👮🏻‍♂️ resumable upload refused: the user's unfinished uploads leave no room",
                );
                Err(DomainError::quota_exceeded(
                    "Too many unfinished uploads: finish or cancel one first",
                )
                .into())
            }
            CreateOutcome::TenantBudgetExceeded { reserved } => {
                tracing::info!(
                    target: "audit",
                    event = "tus.create_rejected",
                    reason = "tenant_inflight_budget_exceeded",
                    caller_id = %caller_id,
                    tenant_id = %Self::tenant_for_audit(),
                    length = new.length,
                    reserved = reserved,
                    budget = self.limits.max_inflight_bytes_per_tenant,
                    "👮🏻‍♂️ resumable upload refused: the tenant's unfinished uploads leave no room",
                );
                Err(DomainError::quota_exceeded(
                    "Too many unfinished uploads in this organisation: try again later",
                )
                .into())
            }
        }
    }

    /// User, drive and tenant quota for `bytes` more in `folder_id`.
    async fn check_quota(
        &self,
        caller_id: Uuid,
        folder_id: Uuid,
        bytes: u64,
    ) -> Result<(), DomainError> {
        match &self.quota {
            Some(q) if bytes > 0 => {
                q.check_upload_quotas_by_folder(caller_id, folder_id, bytes)
                    .await
            }
            _ => Ok(()),
        }
    }

    /// Quota for replacing `file_id`'s content with `new_len` bytes: only
    /// the growth has to fit (the rule every update door applies).
    async fn check_growth_quota(
        &self,
        caller_id: Uuid,
        file_id: Uuid,
        new_len: u64,
    ) -> Result<(), DomainError> {
        let file = self.file_read.get_file(&file_id.to_string()).await?;
        let growth = new_len.saturating_sub(file.size());
        let Some(folder_id) = file.folder_id().and_then(|f| Uuid::parse_str(f).ok()) else {
            return Ok(());
        };
        self.check_quota(caller_id, folder_id, growth).await
    }

    // ── access ───────────────────────────────────────────────────────

    /// The upload, if `caller_id` created it in this tenant. Every other
    /// case is one and the same not-found.
    async fn load_owned(&self, caller_id: Uuid, id: Uuid) -> Result<UploadRecord, DomainError> {
        let not_found = || DomainError::not_found("Upload", id.to_string());
        let Some(record) = self.repo.find(id).await? else {
            self.audit_unresolved(caller_id, id);
            return Err(not_found());
        };
        if record.user_id != caller_id {
            tracing::info!(
                target: "audit",
                event = "tus.access_rejected",
                reason = "not_creator",
                caller_id = %caller_id,
                upload_id = %id,
                creator_id = %record.user_id,
                tenant_id = %Self::tenant_for_audit(),
                "👮🏻‍♂️ resumable upload refused: the caller did not create it",
            );
            return Err(not_found());
        }
        Ok(record)
    }

    /// Audit an id that did not resolve, saying whether it exists in
    /// ANOTHER tenant. Detached and in a platform scope, after the answer
    /// is decided: it cannot change the response or its timing. Same
    /// shape as `ShareService::audit_unresolved_token`.
    fn audit_unresolved(&self, caller_id: Uuid, id: Uuid) {
        let here = Self::tenant_for_audit();
        if !tenant_context::is_multi_tenant() {
            tracing::info!(
                target: "audit",
                event = "tus.access_rejected",
                reason = "unknown_upload",
                caller_id = %caller_id,
                upload_id = %id,
                "👮🏻‍♂️ resumable upload refused: no such upload",
            );
            return;
        }
        let repo = self.repo.clone();
        // Plain `tokio::spawn`: the task must leave the request's tenant
        // scope for the platform scope to apply.
        tokio::spawn(tenant_context::platform_scope(async move {
            match repo.tenant_of(id).await {
                Ok(Some(owner)) => tracing::info!(
                    target: "audit",
                    event = "tus.access_rejected",
                    reason = "upload_of_other_tenant",
                    caller_id = %caller_id,
                    upload_id = %id,
                    request_tenant = %here,
                    upload_tenant = %owner,
                    "👮🏻‍♂️ resumable upload refused: it belongs to another tenant",
                ),
                Ok(None) => tracing::info!(
                    target: "audit",
                    event = "tus.access_rejected",
                    reason = "unknown_upload",
                    caller_id = %caller_id,
                    upload_id = %id,
                    request_tenant = %here,
                    "👮🏻‍♂️ resumable upload refused: no such upload",
                ),
                Err(e) => tracing::warn!(
                    target: "audit",
                    event = "tus.access_rejected",
                    reason = "unresolved_upload",
                    caller_id = %caller_id,
                    upload_id = %id,
                    request_tenant = %here,
                    "👮🏻‍♂️ resumable upload refused; owner lookup failed: {e}",
                ),
            }
        }));
    }

    /// The upload as the creator may see it (HEAD).
    pub async fn status(&self, caller_id: Uuid, id: Uuid) -> Result<UploadRecord, ResumableError> {
        let record = self.load_owned(caller_id, id).await?;
        if record.expired && record.state != UploadState::Completing {
            tracing::info!(
                target: "audit",
                event = "tus.access_rejected",
                reason = "expired",
                caller_id = %caller_id,
                upload_id = %id,
                "👮🏻‍♂️ resumable upload refused: it has expired",
            );
            return Err(ResumableError::Expired);
        }
        Ok(record)
    }

    // ── append ───────────────────────────────────────────────────────

    /// A place to stream a PATCH body to, if `client_offset` is where the
    /// upload stands.
    pub async fn prepare_append(
        &self,
        caller_id: Uuid,
        id: Uuid,
        client_offset: u64,
    ) -> Result<PartSlot, ResumableError> {
        let record = self.status(caller_id, id).await?;
        if record.state == UploadState::Completing {
            return Err(ResumableError::Completing);
        }
        if client_offset != record.offset {
            return Err(ResumableError::OffsetMismatch {
                current: record.offset,
            });
        }
        if record.parts.len() >= MAX_PARTS {
            tracing::info!(
                target: "audit",
                event = "tus.append_rejected",
                reason = "too_many_parts",
                caller_id = %caller_id,
                upload_id = %id,
                "👮🏻‍♂️ resumable upload refused: too many requests for one upload",
            );
            return Err(DomainError::validation_error(format!(
                "This upload already consists of {MAX_PARTS} requests; \
                 cancel it and upload again in larger pieces"
            ))
            .into());
        }
        let (name, path) = self.parts.new_part(id).await?;
        Ok(PartSlot {
            upload_id: id,
            name,
            path,
            offset: record.offset,
            remaining: record.length - record.offset,
        })
    }

    /// The body did not become a part (checksum mismatch, too long, …).
    pub async fn discard_append(&self, slot: &PartSlot) {
        self.parts.discard_part(&slot.path).await;
    }

    /// Record `size` bytes written to `slot`. The part is made durable
    /// first; the offset moves only if the upload is still exactly where
    /// the slot was handed out.
    pub async fn commit_append(
        &self,
        slot: &PartSlot,
        size: u64,
    ) -> Result<UploadRecord, ResumableError> {
        if size == 0 {
            self.parts.discard_part(&slot.path).await;
            return match self.repo.find(slot.upload_id).await? {
                Some(r) => Ok(r),
                None => Err(DomainError::not_found("Upload", slot.upload_id.to_string()).into()),
            };
        }
        if let Err(e) = self.parts.seal(&slot.path).await {
            self.parts.discard_part(&slot.path).await;
            return Err(e.into());
        }
        let moved = match self
            .repo
            .append_part(slot.upload_id, slot.offset, &slot.name, size)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                // Unknown whether the row moved. Leave the part: if the
                // row lists it, it is the upload; if not, the sweep of
                // unlisted files removes it with the upload.
                return Err(e.into());
            }
        };
        if let Some(record) = moved {
            return Ok(record);
        }
        // Lost the race, or the upload went away meanwhile. Nothing was
        // recorded, so these bytes are not part of the upload.
        self.parts.discard_part(&slot.path).await;
        match self.repo.find(slot.upload_id).await? {
            None => Err(DomainError::not_found("Upload", slot.upload_id.to_string()).into()),
            Some(r) if r.expired => Err(ResumableError::Expired),
            Some(r) if r.state == UploadState::Completing => Err(ResumableError::Completing),
            Some(r) => Err(ResumableError::OffsetMismatch { current: r.offset }),
        }
    }

    // ── completion ───────────────────────────────────────────────────

    /// Change the conflict rules of an unfinished upload: how a client
    /// answers a completion that was refused with 409 or 412.
    pub async fn set_policies(
        &self,
        caller_id: Uuid,
        id: Uuid,
        on_conflict: Option<ConflictPolicy>,
        on_stale: Option<StalePolicy>,
    ) -> Result<(), ResumableError> {
        let record = self.status(caller_id, id).await?;
        match record.target {
            UploadTarget::Folder(_) if on_stale.is_some() => Err(DomainError::validation_error(
                "on_stale applies to file_id uploads only",
            )
            .into()),
            UploadTarget::File(_) if on_conflict.is_some() => Err(DomainError::validation_error(
                "on_conflict applies to folder_id uploads only",
            )
            .into()),
            _ => Ok(self.repo.set_policies(id, on_conflict, on_stale).await?),
        }
    }

    /// Claim a fully received upload for completion. `Ok(None)` = there
    /// is nothing to do (already completed, or not fully received).
    pub async fn begin_completion(
        &self,
        caller_id: Uuid,
        id: Uuid,
    ) -> Result<Option<CompletionTicket>, ResumableError> {
        let record = self.load_owned(caller_id, id).await?;
        if record.state == UploadState::Completed || !record.is_fully_received() {
            return Ok(None);
        }
        let Some(claim) = self
            .repo
            .claim_completion(id, COMPLETION_STALE_SECS)
            .await?
        else {
            return match self.repo.find(id).await? {
                None => Err(DomainError::not_found("Upload", id.to_string()).into()),
                Some(r) if r.state == UploadState::Completed => Ok(None),
                Some(r) if r.state == UploadState::Completing => Err(ResumableError::Completing),
                Some(_) => Err(ResumableError::Expired),
            };
        };
        if claim.retaken {
            tracing::warn!(
                target: "audit",
                event = "tus.completion_retaken",
                reason = "stale_completion_claim",
                caller_id = %caller_id,
                upload_id = %id,
                "📝 an earlier completion of this upload was cut off; finishing it now",
            );
        }
        let part_paths = match self
            .parts
            .verified_parts(id, &claim.record.parts, &claim.record.part_sizes)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let _ = self.repo.release_claim(id, claim.claimed_at).await;
                return Err(e.into());
            }
        };
        Ok(Some(CompletionTicket {
            record: claim.record,
            part_paths,
            retaken: claim.retaken,
            previous_claim_at: claim.previous_claim_at,
            claimed_at: claim.claimed_at,
        }))
    }

    /// Heartbeat of a running completion: push the claim's clock forward
    /// so that a retry arriving while a large upload is still being
    /// assembled gets 423 instead of taking the claim over and starting
    /// the assembly again.
    ///
    /// Regression (2026-12-07, size cap removed): the claim was renewed
    /// only right before the write. A completion longer than
    /// `COMPLETION_STALE_SECS` (a very large file, a slow disk) was taken
    /// over by the client's next retry; the first attempt then found its
    /// claim gone and threw its work away, the second took as long again,
    /// and a client that kept asking could keep the upload from ever
    /// finishing. No data was at risk, only the completion.
    ///
    /// A failed renewal is not an error here: `finish_completion` checks
    /// the claim again and is the one place that decides.
    pub async fn keep_claim(&self, ticket: &mut CompletionTicket) {
        match self
            .repo
            .renew_claim(ticket.record.id, ticket.claimed_at)
            .await
        {
            Ok(Some(at)) => ticket.claimed_at = at,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(upload_id = %ticket.record.id, "could not renew a completion claim: {e}");
            }
        }
    }

    /// The assembly failed before any file was written: hand the claim
    /// back so the client can try again.
    pub async fn abort_completion(&self, ticket: &CompletionTicket) {
        if let Err(e) = self
            .repo
            .release_claim(ticket.record.id, ticket.claimed_at)
            .await
        {
            tracing::warn!(upload_id = %ticket.record.id, "could not release a completion claim: {e}");
        }
    }

    /// Store the assembled content as the upload's file.
    ///
    /// Owns `blob`'s reference on every path. `actor` is the caller's
    /// display name, used only in a conflicted copy's file name.
    pub async fn finish_completion(
        &self,
        ticket: CompletionTicket,
        blob: StoredBlob,
        actor: &str,
    ) -> Result<Completed, ResumableError> {
        let record = &ticket.record;
        let id = record.id;
        let caller_id = record.user_id;

        if blob.size != record.length {
            self.uploads.discard_blob(&blob.hash).await;
            self.abort_completion(&ticket).await;
            return Err(DomainError::internal_error(
                "ResumableUpload",
                "assembled content is not the declared length",
            )
            .into());
        }
        // Still ours? A request slower than the stale threshold has been
        // replaced and must not write.
        let claimed_at = match self.repo.renew_claim(id, ticket.claimed_at).await {
            Ok(Some(at)) => at,
            Ok(None) => {
                self.uploads.discard_blob(&blob.hash).await;
                return Err(ResumableError::Completing);
            }
            Err(e) => {
                self.uploads.discard_blob(&blob.hash).await;
                return Err(e.into());
            }
        };

        if ticket.retaken
            && let Some(adopted) = self.adopt_cut_off_result(&ticket, &blob).await
        {
            self.uploads.discard_blob(&blob.hash).await;
            return self.seal_completion(id, claimed_at, adopted).await;
        }

        let saved = self.save(record, blob, actor).await;
        match saved {
            Ok(done) => self.seal_completion(id, claimed_at, done).await,
            Err(e) => {
                tracing::info!(
                    target: "audit",
                    event = "tus.completion_rejected",
                    reason = match e.kind {
                        ErrorKind::AlreadyExists => "name_taken",
                        ErrorKind::PreconditionFailed => "base_version_changed",
                        ErrorKind::QuotaExceeded => "quota_exceeded",
                        ErrorKind::NotFound | ErrorKind::AccessDenied => "target_not_writable",
                        _ => "save_failed",
                    },
                    caller_id = %caller_id,
                    upload_id = %id,
                    "👮🏻‍♂️ resumable upload not stored; its bytes are kept until it expires: {e}",
                );
                if let Err(release) = self.repo.release_claim(id, claimed_at).await {
                    tracing::warn!(upload_id = %id, "could not release a completion claim: {release}");
                }
                Err(e.into())
            }
        }
    }

    /// The permission and quota checks again, then the shared save path.
    async fn save(
        &self,
        record: &UploadRecord,
        blob: StoredBlob,
        actor: &str,
    ) -> Result<Completed, DomainError> {
        let caller_id = record.user_id;
        match record.target {
            UploadTarget::Folder(folder_id) => {
                let checks = async {
                    self.authz
                        .require(
                            Subject::User(caller_id),
                            Permission::Create,
                            Resource::Folder(folder_id),
                        )
                        .await?;
                    let replaces = if record.on_conflict == ConflictPolicy::Replace {
                        self.uploads
                            .find_file_id_by_name(&folder_id.to_string(), &record.filename)
                            .await?
                            .and_then(|f| Uuid::parse_str(&f).ok())
                    } else {
                        None
                    };
                    match replaces {
                        // The update path checks `Update` and the growth.
                        Some(_) => Ok(()),
                        None => self.check_quota(caller_id, folder_id, record.length).await,
                    }
                };
                if let Err(e) = checks.await {
                    self.uploads.discard_blob(&blob.hash).await;
                    return Err(e);
                }
                let (file, kind) = self
                    .uploads
                    .save_new_file_resolving(
                        record.filename.clone(),
                        Some(folder_id.to_string()),
                        record.mime_type.clone(),
                        blob,
                        caller_id,
                        record.source_modified_at,
                        record.on_conflict,
                    )
                    .await?;
                Ok(Completed { file, kind })
            }
            UploadTarget::File(file_id) => {
                let (file, kind) = self
                    .uploads
                    .update_file_content_resolving_with_perms(
                        caller_id,
                        &file_id.to_string(),
                        blob,
                        record.source_modified_at,
                        record.base_hash.as_deref(),
                        record.on_stale,
                        actor,
                    )
                    .await?;
                Ok(Completed { file, kind })
            }
        }
    }

    /// What a completion that was cut off after its write left behind,
    /// so the upload is not stored twice.
    async fn adopt_cut_off_result(
        &self,
        ticket: &CompletionTicket,
        blob: &StoredBlob,
    ) -> Option<Completed> {
        let record = &ticket.record;
        let since = ticket.previous_claim_at?;
        match record.target {
            UploadTarget::Folder(folder_id) => {
                let found = self
                    .repo
                    .find_file_left_by_cut_off_completion(
                        folder_id,
                        &blob.hash,
                        record.user_id,
                        since,
                    )
                    .await
                    .ok()??;
                let file = self.file_read.get_file(&found.to_string()).await.ok()?;
                Some(Completed {
                    file: FileDto::from(file),
                    kind: SaveKind::Created,
                })
            }
            UploadTarget::File(file_id) => {
                let file = self.file_read.get_file(&file_id.to_string()).await.ok()?;
                (file.content_hash() == blob.hash).then(|| Completed {
                    file: FileDto::from(file),
                    kind: SaveKind::Updated,
                })
            }
        }
    }

    async fn seal_completion(
        &self,
        id: Uuid,
        claimed_at: chrono::DateTime<chrono::Utc>,
        done: Completed,
    ) -> Result<Completed, ResumableError> {
        let file_id = Uuid::parse_str(&done.file.id)
            .map_err(|_| DomainError::internal_error("ResumableUpload", "invalid file id"))?;
        // If this fails the file exists and the row still says
        // `completing`: the next request retakes the claim and adopts the
        // file (`adopt_cut_off_result`).
        self.repo.complete_claim(id, claimed_at, file_id).await?;
        if let Err(e) = self.parts.remove_upload(id).await {
            tracing::warn!(upload_id = %id, "could not remove the parts of a completed upload (the cleanup job will): {e}");
        }
        Ok(done)
    }

    /// The assembled content does not match the whole-file checksum the
    /// client declared in `Upload-Metadata` (`checksum`). The upload can
    /// never become a file: its bytes and its row go, as in OpenCloud.
    /// Owns `blob`'s reference.
    pub async fn reject_completion_checksum(
        &self,
        ticket: &CompletionTicket,
        blob: StoredBlob,
        algorithm: &str,
    ) {
        let id = ticket.record.id;
        self.uploads.discard_blob(&blob.hash).await;
        tracing::info!(
            target: "audit",
            event = "tus.completion_rejected",
            reason = "checksum_mismatch",
            caller_id = %ticket.record.user_id,
            upload_id = %id,
            algorithm = algorithm,
            "👮🏻‍♂️ resumable upload discarded: its content does not match the checksum its creator declared",
        );
        match self.repo.delete_claimed(id, ticket.claimed_at).await {
            Ok(true) => {
                if let Err(e) = self.parts.remove_upload(id).await {
                    tracing::warn!(upload_id = %id, "could not remove the parts of a discarded upload (the cleanup job will): {e}");
                }
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(upload_id = %id, "could not remove a discarded upload (it expires on its own): {e}");
                self.abort_completion(ticket).await;
            }
        }
    }

    // ── a tenant's administrators ────────────────────────────────────
    //
    // Administrators may SEE and REMOVE the unfinished uploads of their
    // own tenant. They may not continue one: every byte-carrying call
    // above stays creator-only. The repository is tenant-scoped by
    // row-level security, so another tenant's uploads are not in reach
    // of any of these, whatever id is passed.

    /// Unfinished uploads of the caller's tenant, in id order.
    pub async fn list_unfinished_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        expired: Option<bool>,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<UploadRecord>, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        self.repo.list_unfinished(expired, after, limit).await
    }

    /// Remove one unfinished upload of the caller's tenant.
    pub async fn remove_unfinished_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        id: Uuid,
    ) -> Result<(), ResumableError> {
        users.require_admin_caller(authorization, caller_id).await?;
        let not_found = || DomainError::not_found("Upload", id.to_string());
        let Some(record) = self.repo.find(id).await? else {
            // Names the owning tenant in the audit log when the id is
            // another tenant's; the answer is the same 404 either way.
            self.audit_unresolved(caller_id, id);
            return Err(not_found().into());
        };
        if record.state == UploadState::Completed {
            tracing::info!(
                target: "audit",
                event = "tus.admin_remove_rejected",
                reason = "already_completed",
                caller_id = %caller_id,
                upload_id = %id,
                "👮🏻‍♂️ administrator's removal refused: the upload is already a file",
            );
            return Err(not_found().into());
        }
        if !self
            .repo
            .delete_unfinished(id, COMPLETION_STALE_SECS)
            .await?
        {
            return match self.repo.find(id).await? {
                Some(r) if r.state == UploadState::Completing => {
                    tracing::info!(
                        target: "audit",
                        event = "tus.admin_remove_rejected",
                        reason = "completing",
                        caller_id = %caller_id,
                        upload_id = %id,
                        "👮🏻‍♂️ administrator's removal refused: the upload is being completed",
                    );
                    Err(ResumableError::Completing)
                }
                _ => Err(not_found().into()),
            };
        }
        tracing::info!(
            target: "audit",
            event = "tus.admin_upload_removed",
            reason = if record.expired { "expired" } else { "unfinished" },
            caller_id = %caller_id,
            upload_id = %id,
            creator_id = %record.user_id,
            tenant_id = %Self::tenant_for_audit(),
            received = record.offset,
            length = record.length,
            "🧽 an administrator removed an unfinished upload",
        );
        if let Err(e) = self.parts.remove_upload(id).await {
            tracing::warn!(upload_id = %id, "could not remove the parts of a removed upload (the cleanup job will): {e}");
        }
        Ok(())
    }

    /// Remove every expired upload of the caller's tenant now, instead of
    /// waiting for the cleanup job. Bytes first, then the row, like the
    /// job; an upload whose bytes cannot be removed keeps its row and is
    /// counted as failed.
    pub async fn clear_expired_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
    ) -> Result<ExpiredCleared, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        let mut done = ExpiredCleared::default();
        let mut cursor = None;
        loop {
            let page = self
                .repo
                .expired_page(cursor, ADMIN_CLEAR_PAGE, COMPLETION_STALE_SECS)
                .await?;
            let Some(last) = page.last().copied() else {
                break;
            };
            for id in page {
                match self.parts.remove_upload(id).await {
                    Ok(()) => {
                        if self.repo.delete_expired(id).await? {
                            done.removed += 1;
                            tracing::info!(
                                target: "audit",
                                event = "tus.upload_expired",
                                reason = "cleared_by_admin",
                                caller_id = %caller_id,
                                upload_id = %id,
                                "🧽 expired resumable upload removed by an administrator",
                            );
                        }
                    }
                    Err(e) => {
                        done.failed += 1;
                        tracing::error!(
                            target: "audit",
                            event = "tus.upload_expiry_failed",
                            reason = "partial_bytes_unlink_failed",
                            caller_id = %caller_id,
                            upload_id = %id,
                            "👮🏻‍♂️ could not remove the bytes of an expired upload; its row is kept: {e}",
                        );
                    }
                }
            }
            cursor = Some(last);
        }
        tracing::info!(
            target: "audit",
            event = "tus.admin_expired_cleared",
            reason = if done.failed == 0 { "ok" } else { "partial" },
            caller_id = %caller_id,
            tenant_id = %Self::tenant_for_audit(),
            removed = done.removed,
            failed = done.failed,
            "🧽 an administrator cleared the tenant's expired uploads",
        );
        Ok(done)
    }

    // ── terminate ────────────────────────────────────────────────────

    /// Cancel an upload and free its bytes (tus termination).
    pub async fn terminate(&self, caller_id: Uuid, id: Uuid) -> Result<(), ResumableError> {
        let record = self.load_owned(caller_id, id).await?;
        if record.state == UploadState::Completing && !record.expired {
            return Err(ResumableError::Completing);
        }
        if !self.repo.delete(id, caller_id).await? {
            return match self.repo.find(id).await? {
                Some(r) if r.state == UploadState::Completing => Err(ResumableError::Completing),
                _ => Err(DomainError::not_found("Upload", id.to_string()).into()),
            };
        }
        if let Err(e) = self.parts.remove_upload(id).await {
            tracing::warn!(upload_id = %id, "could not remove the parts of a cancelled upload (the cleanup job will): {e}");
        }
        Ok(())
    }
}

#[cfg(feature = "integration_tests")]
#[allow(dead_code, unused_imports)]
#[path = "resumable_upload_service_it.rs"]
mod integration_tests;
