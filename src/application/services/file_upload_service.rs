use std::sync::Arc;
use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::file_lifecycle::{FileLifecycleHook, WriteSource};
use crate::application::ports::file_ports::{FileUploadUseCase, StoredBlob};
use crate::application::ports::resource_access_hook::ResourceAccessHook;
use crate::application::ports::resumable_upload_ports::{SaveKind, StalePolicy};
use crate::application::ports::storage_ports::{FileReadPort, FileWritePort, StorageUsagePort};
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::errors::DomainError;
use crate::domain::errors::ErrorKind;
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::name_conflict::{ConflictPolicy, conflicted_copy_name};
use crate::domain::services::path_service::normalize_storage_name;
use crate::infrastructure::repositories::pg::FileBlobReadRepository;
use crate::infrastructure::repositories::pg::FileBlobWriteRepository;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::file_content_cache::FileContentCache;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use tracing::{Instrument, info, warn};

/// Service for file upload operations.
///
/// Content never passes through this service: the interface layer streams
/// the request body straight into the CDC chunk store (no spool file, no
/// full-body buffering) and hands over a [`StoredBlob`] reference. This
/// service registers the metadata row, keeps caches coherent and fires
/// lifecycle hooks. Blob-reference ownership is consumed by the write
/// port, which releases it on failure — callers never compensate.
pub struct FileUploadService {
    /// Write port — registers file rows against ingested blobs.
    file_write: Arc<FileBlobWriteRepository>,
    /// Read port — needed for WebDAV/WOPI update-by-path.
    file_read: Option<Arc<FileBlobReadRepository>>,
    /// Optional storage usage tracking
    storage_usage_service: Option<Arc<StorageUsageService>>,
    /// Content cache — invalidated on file update so stale content is never served.
    content_cache: Option<Arc<FileContentCache>>,
    /// Single lifecycle dispatcher — fires on_file_created / on_file_updated.
    file_lifecycle_hook: Option<Arc<dyn FileLifecycleHook>>,
    /// Read-event hook — fires "caller just touched this file" so Recent
    /// records uploads / overwrites alongside reads. Distinct from
    /// `file_lifecycle_hook` because the lifecycle dispatcher only knows
    /// `(file_id, blob_hash, content_type)`; the recording side needs the
    /// `caller_id` the service already has in hand.
    resource_access_hook: Option<Arc<dyn ResourceAccessHook>>,
    /// ReBAC engine — enforces `Permission::Update` on
    /// overwrite-existing and `Permission::Create` on new-file paths
    /// inside `update_file_streaming_with_perms`. Optional at the
    /// struct level for the minimal test constructors (`new`,
    /// `new_with_read`) but the WebDAV/NC/WOPI put paths refuse
    /// (fail-closed internal error) if this isn't wired. Set by
    /// either `with_instant_upload` or `with_authorization` — both
    /// stash the same Arc so DI callers wiring instant upload get
    /// the streaming gate for free.
    authorization: Option<Arc<PgAclEngine>>,
    /// Dependencies of the instant-upload path
    /// (`create_file_from_owned_blob_with_perms`); `None` in minimal test
    /// wiring.
    instant_upload: Option<InstantUploadDeps>,
    /// Message bus. When wired, `upload_file_streaming`
    /// publishes a `FileCreated` event on `Topic::Folder(parent_id)`
    /// after the DB commit — subscribers see the new file appear in
    /// their live folder view. Optional so stub / test factories can
    /// build the service without a bus; a `None` bus is a silent no-op
    /// on the publish path.
    bus: Option<Arc<dyn crate::application::ports::message_bus_ports::MessageBus>>,
}

/// Everything the instant-upload path needs beyond the upload service's own
/// ports: permission checks, the dedup index, and quota enforcement.
struct InstantUploadDeps {
    authz: Arc<PgAclEngine>,
    dedup: Arc<BlobHandler>,
    quota: Arc<StorageUsageService>,
}

impl FileUploadService {
    /// Constructor with write port only (minimal).
    pub fn new(file_repository: Arc<FileBlobWriteRepository>) -> Self {
        Self {
            file_write: file_repository,
            file_read: None,
            storage_usage_service: None,
            content_cache: None,
            file_lifecycle_hook: None,
            resource_access_hook: None,
            authorization: None,
            instant_upload: None,
            bus: None,
        }
    }

    /// Constructor for blob-storage model: write + read ports.
    pub fn new_with_read(
        file_write: Arc<FileBlobWriteRepository>,
        file_read: Arc<FileBlobReadRepository>,
    ) -> Self {
        Self {
            file_write,
            file_read: Some(file_read),
            storage_usage_service: None,
            content_cache: None,
            file_lifecycle_hook: None,
            resource_access_hook: None,
            authorization: None,
            instant_upload: None,
            bus: None,
        }
    }

    /// Wires the authorization engine used by
    /// `update_file_streaming_with_perms` on the WebDAV / NC / WOPI
    /// PUT path. Independent of `with_instant_upload` so callers can
    /// enable the streaming gate without also opting into the
    /// dedup-instant-upload check (test wiring, minimal deployments).
    pub fn with_authorization(mut self, authz: Arc<PgAclEngine>) -> Self {
        self.authorization = Some(authz);
        self
    }

    /// Wire the message bus. Enables live folder-view updates:
    /// after `upload_file_streaming` commits, a `FileCreated` event
    /// fires on `Topic::Folder(parent_id)` — subscribers see the new
    /// file appear without polling.
    pub fn with_message_bus(
        mut self,
        bus: Arc<dyn crate::application::ports::message_bus_ports::MessageBus>,
    ) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Wires the authorization engine, dedup index and quota service that
    /// power the instant-upload path.
    ///
    /// Also stashes the `authz` handle in `self.authorization` so
    /// DI callers wiring instant upload get the streaming-put gate
    /// for free — a single `Arc` clone, no behavioural coupling.
    pub fn with_instant_upload(
        mut self,
        authz: Arc<PgAclEngine>,
        dedup: Arc<BlobHandler>,
        quota: Arc<StorageUsageService>,
    ) -> Self {
        self.authorization = Some(authz.clone());
        self.instant_upload = Some(InstantUploadDeps {
            authz,
            dedup,
            quota,
        });
        self
    }

    /// Configures the content cache for invalidation on file updates.
    pub fn with_content_cache(mut self, cache: Arc<FileContentCache>) -> Self {
        self.content_cache = Some(cache);
        self
    }

    /// Registers the lifecycle hook dispatcher (thumbnails, audio metadata, …).
    pub fn with_file_lifecycle_hook(mut self, hook: Arc<dyn FileLifecycleHook>) -> Self {
        self.file_lifecycle_hook = Some(hook);
        self
    }

    /// Registers the read/write access hook (Recent list recorder).
    pub fn with_resource_access_hook(mut self, hook: Arc<dyn ResourceAccessHook>) -> Self {
        self.resource_access_hook = Some(hook);
        self
    }

    /// Internal helper: fire the access hook if registered.
    fn notify_file_accessed(&self, caller_id: Uuid, file_id: &str) {
        if let Some(hook) = &self.resource_access_hook {
            hook.on_file_accessed(caller_id, file_id);
        }
    }

    /// Configures the storage usage service
    pub fn with_storage_usage_service(
        mut self,
        storage_usage_service: Arc<StorageUsageService>,
    ) -> Self {
        self.storage_usage_service = Some(storage_usage_service);
        self
    }

    // ── Instant upload (zero content bytes) ──────────────────────

    /// Register a new file row pointing at a blob the caller **already
    /// owns** — the instant-upload path: the client proved it has the
    /// content by hash, so no bytes travel and no chunk is written. Pure
    /// metadata: one ref_count bump + one row INSERT.
    ///
    /// Security model (mirrors `GET /api/dedup/check/{hash}`):
    /// - The caller must have `Create` permission on the target folder.
    /// - The hash is only claimable when the caller owns at least one
    ///   non-trashed file referencing it — never a global content oracle.
    ///   A non-owned hash returns `NotFound` (anti-enumeration: same shape
    ///   as "no such blob") and emits an `instant_upload.rejected` audit
    ///   event with the real reason.
    /// - Quota is enforced on the logical size, exactly like a byte upload.
    pub async fn create_file_from_owned_blob_with_perms(
        &self,
        caller_id: Uuid,
        name: String,
        folder_id: String,
        hash: &str,
        source_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
    ) -> Result<FileDto, DomainError> {
        let Some(InstantUploadDeps {
            authz,
            dedup,
            quota,
        }) = &self.instant_upload
        else {
            return Err(DomainError::internal_error(
                "FileUpload",
                "instant upload is not wired (authz/dedup/quota missing)",
            ));
        };

        // ── AuthZ: Create on the target folder ───────────────────
        let folder_uuid = Uuid::parse_str(&folder_id)
            .map_err(|_| DomainError::not_found("Folder", folder_id.clone()))?;
        authz
            .require(
                Subject::User(caller_id),
                Permission::Create,
                Resource::Folder(folder_uuid),
            )
            .await?;

        // ── Ownership: only blobs the caller can already read ────
        if !dedup
            .user_owns_blob_reference(hash, &caller_id.to_string())
            .await
        {
            tracing::info!(
                target: "audit",
                event = "instant_upload.rejected",
                reason = "hash_not_owned",
                caller_id = %caller_id,
                blob_hash = %hash,
                "👮🏻‍♂️ Instant upload rejected: caller owns no file referencing the claimed hash",
            );
            return Err(DomainError::not_found("Blob", hash));
        }

        let Some(metadata) = dedup.get_blob_metadata(hash).await else {
            // Lost a race with the last-reference delete — same shape as
            // "never existed".
            return Err(DomainError::not_found("Blob", hash));
        };

        // ── Quota on the logical size, before taking any reference ──
        //
        // Two caps apply, same order and same comparison as every other
        // upload path:
        //   1. User envelope (`auth.users.storage_quota_bytes`) — caps
        //      the SUM across the caller's personal drives.
        //   2. Per-drive (`storage.drives.quota_bytes`) — caps the drive
        //      the target folder lives in. Pre-fix the instant path ran
        //      only step 1, which admitted dedup-hit uploads past a
        //      shared/explicit drive quota: the user envelope is
        //      typically far looser than a per-drive cap (or NULL for
        //      admins), so a tenant well under envelope could still blow
        //      the drive's budget and `drives.used_bytes` would compound
        //      past `quota_bytes`. Sibling paths that already enforce
        //      step 2: `file_handler.rs::upload_file_impl` line 462,
        //      `chunked_upload_handler.rs::finish_upload` line 236,
        //      `delta_upload_service.rs::commit_delta_upload` line 393,
        //      `nextcloud/webdav_handler.rs::put_file` line ~1000.
        quota.check_storage_quota(caller_id, metadata.size).await?;
        quota
            .check_drive_quota_by_folder(folder_uuid, metadata.size)
            .await?;

        // The manifest knows the original content type; fall back to the
        // new name's extension when the stored one is generic.
        let claimed = metadata.content_type.as_deref().unwrap_or("");
        // The empty-string fallback lives in `refine_content_type` now —
        // see its step 4 for why it belongs there and not here.
        let content_type = crate::common::mime_detect::refine_content_type(&[], &name, claimed);

        // Take the reference the row registration will consume (it releases
        // it again on any failure). A concurrent GC between the ownership
        // check and this bump surfaces as NotFound — the client falls back
        // to a normal byte upload.
        dedup.add_reference(hash).await?;

        let dto = self
            .upload_file_streaming_on_conflict(
                name,
                Some(folder_id),
                content_type,
                StoredBlob {
                    hash: hash.to_string(),
                    size: metadata.size,
                    is_new_blob: false,
                },
                caller_id,
                // §9 — the caller's asserted source mtime, already rounded
                // and validated by the handler. This endpoint is
                // `uploadOneFile`'s first short-circuit, so without its own
                // slot a re-upload of already-owned content lost the mtime
                // even for a small file.
                source_modified_at,
                on_conflict,
            )
            .await?;

        info!(
            "⚡ INSTANT UPLOAD: {} ({} bytes, 0 transferred, ID: {})",
            dto.name, metadata.size, dto.id
        );
        Ok(dto)
    }

    /// Replace an existing file's content from a blob the caller **already owns**
    /// (`POST /api/files/by-hash` with `file_id`) — zero content bytes cross
    /// the wire. Enforces `Permission::Update`, ownership of `hash`,
    /// differential quota (`new_size - old_size`), and optional CAS
    /// `expected_hash`.
    pub async fn update_file_from_owned_blob_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        hash: &str,
        source_modified_at: Option<i64>,
        expected_hash: Option<&str>,
    ) -> Result<FileDto, DomainError> {
        let Some(InstantUploadDeps { authz, dedup, .. }) = &self.instant_upload else {
            return Err(DomainError::internal_error(
                "FileUpload",
                "instant upload is not wired (authz/dedup/quota missing)",
            ));
        };

        let file_uuid = Uuid::parse_str(file_id)
            .map_err(|_| DomainError::not_found("File", file_id.to_string()))?;
        authz
            .require(
                Subject::User(caller_id),
                Permission::Update,
                Resource::File(file_uuid),
            )
            .await?;

        if !dedup
            .user_owns_blob_reference(hash, &caller_id.to_string())
            .await
        {
            tracing::info!(
                target: "audit",
                event = "instant_upload.rejected",
                reason = "hash_not_owned",
                caller_id = %caller_id,
                blob_hash = %hash,
                "👮🏻‍♂️ Instant replace rejected: caller owns no file referencing the claimed hash",
            );
            return Err(DomainError::not_found("Blob", hash));
        }

        let Some(metadata) = dedup.get_blob_metadata(hash).await else {
            return Err(DomainError::not_found("Blob", hash));
        };

        dedup.add_reference(hash).await?;

        let dto = self
            .update_file_content_by_id_with_perms(
                caller_id,
                file_id,
                StoredBlob {
                    hash: hash.to_string(),
                    size: metadata.size,
                    is_new_blob: false,
                },
                source_modified_at,
                expected_hash,
            )
            .await?;

        info!(
            "⚡ INSTANT REPLACE: {} ({} bytes, 0 transferred, ID: {})",
            dto.name, metadata.size, dto.id
        );
        Ok(dto)
    }

    /// Swap an existing file's content to an already-ingested blob — used by
    /// delta-upload commit (`Update`), `PUT /api/files/{id}/content`, and
    /// instant replace.
    ///
    /// Enforces `Permission::Update` on the file, differential quota on any
    /// size growth, and optional CAS `expected_hash` (`PreconditionFailed`).
    /// Takes ownership of `blob`'s reference and releases it on any failure
    /// before reaching `update_file_content_with_blob`.
    pub async fn update_file_content_by_id_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        blob: StoredBlob,
        source_modified_at: Option<i64>,
        expected_hash: Option<&str>,
    ) -> Result<FileDto, DomainError> {
        let Some(authz) = &self.authorization else {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(DomainError::internal_error(
                "FileUpload",
                "update_file_content_by_id_with_perms called without authorization engine wired",
            ));
        };
        let Some(file_read) = &self.file_read else {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(DomainError::internal_error(
                "FileUpload",
                "read port is not wired",
            ));
        };

        let Ok(file_uuid) = Uuid::parse_str(file_id) else {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(DomainError::not_found("File", file_id.to_string()));
        };
        if let Err(e) = authz
            .require(
                Subject::User(caller_id),
                Permission::Update,
                Resource::File(file_uuid),
            )
            .await
        {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(e);
        }

        let file = match file_read.get_file(file_id).await {
            Ok(f) => f,
            Err(e) => {
                self.file_write.release_uncommitted_blob(&blob.hash).await;
                return Err(e);
            }
        };
        let old_size = file.size();
        let growth = blob.size.saturating_sub(old_size);
        if growth > 0
            && let Some(quota) = self.quota_service()
        {
            if let Err(e) = quota.check_storage_quota(caller_id, growth).await {
                self.file_write.release_uncommitted_blob(&blob.hash).await;
                return Err(e);
            }
            if let Some(folder_uuid) = file.folder_id().and_then(|s| Uuid::parse_str(s).ok())
                && let Err(e) = quota.check_drive_quota_by_folder(folder_uuid, growth).await
            {
                self.file_write.release_uncommitted_blob(&blob.hash).await;
                return Err(e);
            }
        }

        let (new_hash, updated_at) = self
            .file_write
            .update_file_content_with_blob(
                file_id,
                &blob.hash,
                blob.size,
                // §9 — the client's asserted source mtime.
                source_modified_at,
                caller_id,
                expected_hash,
            )
            .await?;
        // The file maps to a different blob now — stale cached content must
        // never be served for the rest of its TTI window.
        if let Some(cc) = &self.content_cache {
            cc.invalidate(file_id).await;
        }

        let parts = file.into_parts();
        let updated = crate::domain::entities::file::File::with_timestamps_and_blob_hash(
            parts.id,
            parts.name,
            parts.storage_path,
            blob.size,
            parts.mime_type,
            parts.folder_id,
            parts.created_at,
            updated_at as u64,
            new_hash,
        )
        .map_err(|e| DomainError::internal_error("FileUpload", format!("rebuild entity: {e}")))?;
        let dto = FileDto::from(updated);
        self.apply_storage_usage_delta(
            blob.size as i64 - old_size as i64,
            &dto.folder_id,
            caller_id,
        );
        if let Some(hook) = &self.file_lifecycle_hook {
            hook.on_file_updated(
                file_id,
                &dto.content_hash,
                &dto.mime_type,
                WriteSource::External,
            );
        }
        // Record the swap so Recent reflects the updated file.
        self.notify_file_accessed(caller_id, file_id);
        Ok(dto)
    }

    // ── private helpers ──────────────────────────────────────────

    /// The quota service, whichever dependency set wired it.
    fn quota_service(&self) -> Option<&Arc<StorageUsageService>> {
        self.storage_usage_service
            .as_ref()
            .or_else(|| self.instant_upload.as_ref().map(|d| &d.quota))
    }

    /// Bump the owner's cached storage usage after a successful upload.
    ///
    /// Incremental (`+size`, O(1)) and fire-and-forget on a background task, so
    /// it adds neither latency nor a `SUM(size)` over the user's whole library
    /// to the upload path (the previous full recompute was O(N) per upload,
    /// O(N²) for a bulk upload). Drift — e.g. deletes, which don't decrement —
    /// is reconciled by the periodic sweep.
    ///
    /// Post-D7: `file.owner_id` is now nullable and unpopulated on new
    /// rows, so the envelope owner comes from `caller_id` (the user who
    /// just did the upload). The user-side delta is guarded by
    /// `add_user_storage_usage_delta_if_personal` — it only fires when
    /// the target drive is `kind='personal'`, so a shared-drive upload
    /// still doesn't touch any user envelope.
    fn maybe_update_storage_usage(&self, file: &FileDto, caller_id: Uuid) {
        self.apply_storage_usage_delta(file.size as i64, &file.folder_id, caller_id);
    }

    /// Same as [`Self::maybe_update_storage_usage`] but takes an explicit
    /// `delta` instead of assuming "whole file size" — the overwrite path
    /// (`update_file_streaming_with_perms`) needs `new_size - old_size`,
    /// not the new size added a second time on top of what the old
    /// content already contributed.
    fn apply_storage_usage_delta(&self, delta: i64, folder_id: &Option<String>, caller_id: Uuid) {
        let Some(storage_service) = &self.storage_usage_service else {
            return;
        };
        if delta == 0 {
            return;
        }

        let owner = Some(caller_id);
        let folder = folder_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());

        // Per-user delta — only when the target drive is `kind='personal'`.
        // The user envelope (`auth.users.storage_quota_bytes`) caps the SUM
        // of `used_bytes` across the user's personal drives; shared-drive
        // uploads do NOT count against any user. See
        // `docs/plan/drive.md` §7.
        //
        // The discrimination happens in one SQL statement via an EXISTS
        // subquery on the folder's drive kind — no extra round-trip vs
        // the unconditional delta. Without a folder id (root-level
        // upload — folder service refuses these) the user-side delta is
        // simply skipped; the sweep reconciles regardless.
        if let (Some(owner), Some(folder)) = (owner, folder) {
            let service_clone = Arc::clone(storage_service);
            crate::common::tenant_context::spawn(
                async move {
                    if let Err(e) = service_clone
                        .add_user_storage_usage_delta_if_personal(owner, folder, delta)
                        .await
                    {
                        warn!("Failed to bump user storage for {owner} (folder {folder}): {e}");
                    }
                }
                .in_current_span(),
            );
        }

        // Per-drive delta (D4) — same fire-and-forget shape, resolves
        // the drive id from the file's parent folder in one SQL
        // statement. `storage.drives.used_bytes` is what the per-drive
        // quota check and the picker quota bar read; drift from
        // deletes / trash is reconciled by the same sweep that handles
        // user-side drift.
        if let Some(folder) = folder {
            let service_clone = Arc::clone(storage_service);
            crate::common::tenant_context::spawn(
                async move {
                    if let Err(e) = service_clone
                        .add_drive_storage_usage_delta_by_folder(folder, delta)
                        .await
                    {
                        warn!("Failed to bump drive usage for folder {folder}: {e}");
                    }
                }
                .in_current_span(),
            );
        }
    }
}

/// Where `update_file_streaming_with_perms` writes, once its checks pass.
enum StreamingTarget {
    Overwrite(crate::domain::entities::file::File),
    Create {
        parent_id: Option<String>,
        filename: String,
    },
}

impl FileUploadService {
    /// Every check `update_file_streaming_with_perms` runs before it
    /// hands the blob to the write port: existence probe, AuthZ, parent
    /// lookup. Split out so a refusal here can release the reference.
    async fn resolve_streaming_target(
        &self,
        path: &str,
        drive_id: Uuid,
        caller_id: Uuid,
    ) -> Result<StreamingTarget, DomainError> {
        let Some(authz) = &self.authorization else {
            return Err(DomainError::internal_error(
                "FileUpload",
                "update_file_streaming_with_perms called without authorization engine wired",
            ));
        };

        // Try to find the existing file first
        if let Some(file_read) = &self.file_read
            && let Some(file) = file_read.find_file_by_path(path, drive_id).await?
        {
            // Overwrite branch — caller must have `Update` on the
            // target file. Denial routes through `require` → 404
            // (anti-enum, matches read-side shape). Before the D7
            // audit this whole branch ran unchecked; Viewer members
            // of shared drives could PUT freely.
            let file_uuid = Uuid::parse_str(file.id()).map_err(|_| {
                DomainError::internal_error("FileUpload", "invalid file id from repository")
            })?;
            authz
                .require(
                    Subject::User(caller_id),
                    Permission::Update,
                    Resource::File(file_uuid),
                )
                .await?;
            return Ok(StreamingTarget::Overwrite(file));
        }

        // File doesn't exist — create it via streaming upload
        let path_normalized = path.trim_start_matches('/').trim_end_matches('/');
        let (_, filename) = if let Some(idx) = path_normalized.rfind('/') {
            (&path_normalized[..idx], &path_normalized[idx + 1..])
        } else {
            ("", path_normalized)
        };

        // get_parent_folder_id expects the full file path — it strips the
        // last segment (filename) internally to find the parent folder.
        // `drive_id` scopes the parent lookup to the same drive as the
        // incoming write (post-D0 `storage.folders.path` repeats across
        // drives).
        let parent_id = if path_normalized.contains('/') {
            if let Some(file_read) = &self.file_read {
                file_read
                    .get_parent_folder_id(path_normalized, drive_id)
                    .await
                    .ok()
            } else {
                None
            }
        } else {
            None
        };

        // Create branch — caller must have `Create` on the parent
        // scope. Two cases:
        //   * `parent_id.is_some()` → caller needs Create on the
        //     parent Folder resource.
        //   * `parent_id.is_none()` → the write lands at the drive
        //     root (either the path was single-segment, or the
        //     parent-folder lookup failed). We require Create on
        //     the Drive itself — bundled with owner/editor/contributor
        //     role_grants, refused for viewer/commenter.
        let create_resource = match &parent_id {
            Some(pid) => {
                let uuid = Uuid::parse_str(pid).map_err(|_| {
                    DomainError::internal_error("FileUpload", "invalid parent folder id")
                })?;
                Resource::Folder(uuid)
            }
            None => Resource::Drive(drive_id),
        };
        authz
            .require(
                Subject::User(caller_id),
                Permission::Create,
                create_resource,
            )
            .await?;
        Ok(StreamingTarget::Create {
            parent_id,
            filename: filename.to_string(),
        })
    }
}

impl FileUploadService {
    /// The live file holding `name` in `folder_id`, if any.
    pub async fn find_file_id_by_name(
        &self,
        folder_id: &str,
        name: &str,
    ) -> Result<Option<String>, DomainError> {
        self.file_write.find_file_id_by_name(folder_id, name).await
    }

    /// Give back the reference of an ingested blob that will not become
    /// a file after all.
    pub async fn discard_blob(&self, hash: &str) {
        self.file_write.release_uncommitted_blob(hash).await;
    }

    /// Store an ingested blob as a new file named `name`, resolving a
    /// name collision by `on_conflict`. Says how it was stored.
    ///
    /// Every create door funnels here (REST multipart, by-hash, delta,
    /// chunked, drops, tus), so the three policies mean the same thing at
    /// each of them:
    ///
    /// - `Fail`: 409 when another file holds the name (identical content
    ///   is the idempotent re-upload and returns that file).
    /// - `Rename`: the first free ` (2)`, ` (3)`, … sibling name.
    /// - `Replace`: new content of the file that holds the name. That is
    ///   an UPDATE of someone's file, so it goes through
    ///   [`Self::update_file_content_by_id_with_perms`] and needs
    ///   `Update` on it; the previous content becomes a version there.
    ///
    /// The caller has already checked `Create` on the folder. Consumes
    /// `blob`'s reference on every path.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_new_file_resolving(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob: StoredBlob,
        caller_id: Uuid,
        source_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
    ) -> Result<(FileDto, SaveKind), DomainError> {
        let requested = normalize_storage_name(&name);
        let (Some(fid), ConflictPolicy::Replace) = (folder_id.clone(), on_conflict) else {
            let dto = self
                .create_new_file(
                    name,
                    folder_id,
                    content_type,
                    blob,
                    caller_id,
                    source_modified_at,
                    on_conflict,
                )
                .await?;
            let kind = if dto.name == requested {
                SaveKind::Created
            } else {
                SaveKind::Renamed
            };
            return Ok((dto, kind));
        };

        // The insert releases the reference when the name is taken, and
        // the content must stay referenced for the update that follows:
        // a second reference bridges the two (see
        // `hold_extra_blob_reference`).
        if let Err(e) = self.file_write.hold_extra_blob_reference(&blob.hash).await {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(e);
        }
        let hash = blob.hash.clone();
        let size = blob.size;
        match self
            .create_new_file(
                name.clone(),
                Some(fid.clone()),
                content_type,
                blob,
                caller_id,
                source_modified_at,
                ConflictPolicy::Fail,
            )
            .await
        {
            Ok(dto) => {
                self.file_write.release_uncommitted_blob(&hash).await;
                Ok((dto, SaveKind::Created))
            }
            Err(taken) if taken.kind == ErrorKind::AlreadyExists => {
                let existing = match self.file_write.find_file_id_by_name(&fid, &name).await {
                    Ok(Some(id)) => id,
                    // Gone again between the insert and the lookup: report
                    // the collision the insert saw; a retry will create.
                    Ok(None) => {
                        self.file_write.release_uncommitted_blob(&hash).await;
                        return Err(taken);
                    }
                    Err(e) => {
                        self.file_write.release_uncommitted_blob(&hash).await;
                        return Err(e);
                    }
                };
                let dto = self
                    .update_file_content_by_id_with_perms(
                        caller_id,
                        &existing,
                        StoredBlob {
                            hash,
                            size,
                            is_new_blob: false,
                        },
                        source_modified_at,
                        None,
                    )
                    .await?;
                Ok((dto, SaveKind::Updated))
            }
            Err(e) => {
                self.file_write.release_uncommitted_blob(&hash).await;
                Err(e)
            }
        }
    }

    /// Swap an existing file's content, with a rule for the case where
    /// the file changed since the writer read it (`expected_hash` no
    /// longer matches).
    ///
    /// - [`StalePolicy::Fail`]: `PreconditionFailed` (412), exactly
    ///   [`Self::update_file_content_by_id_with_perms`].
    /// - [`StalePolicy::ConflictedCopy`]: the file is left as it is and
    ///   the content is stored next to it as
    ///   `<name> (conflicted copy <date> <user>).<ext>`. Needs `Create`
    ///   on the file's folder and room in its quotas; when either is
    ///   missing the answer stays the 412, so the option can never turn
    ///   a refusal into something weaker than a refusal.
    ///
    /// Without `expected_hash` there is no precondition and the write is
    /// the unconditional overwrite it always was (the old content is kept
    /// as a version when versions are on).
    ///
    /// Shared by tus completion, `PUT /api/files/{id}/content` and the
    /// WebDAV PUT doors. Consumes `blob`'s reference on every path.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_file_content_resolving_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        blob: StoredBlob,
        source_modified_at: Option<i64>,
        expected_hash: Option<&str>,
        on_stale: StalePolicy,
        actor: &str,
    ) -> Result<(FileDto, SaveKind), DomainError> {
        if on_stale == StalePolicy::Fail || expected_hash.is_none() {
            return self
                .update_file_content_by_id_with_perms(
                    caller_id,
                    file_id,
                    blob,
                    source_modified_at,
                    expected_hash,
                )
                .await
                .map(|dto| (dto, SaveKind::Updated));
        }

        if let Err(e) = self.file_write.hold_extra_blob_reference(&blob.hash).await {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(e);
        }
        let hash = blob.hash.clone();
        let size = blob.size;
        let stale = match self
            .update_file_content_by_id_with_perms(
                caller_id,
                file_id,
                blob,
                source_modified_at,
                expected_hash,
            )
            .await
        {
            Ok(dto) => {
                self.file_write.release_uncommitted_blob(&hash).await;
                return Ok((dto, SaveKind::Updated));
            }
            Err(e) if e.kind == ErrorKind::PreconditionFailed => e,
            Err(e) => {
                self.file_write.release_uncommitted_blob(&hash).await;
                return Err(e);
            }
        };

        // The update got as far as its compare-and-swap, so the caller
        // holds `Update` on the file. What is left to decide is whether
        // they may add a file beside it.
        match self
            .save_conflicted_copy(caller_id, file_id, &hash, size, source_modified_at, actor)
            .await
        {
            Ok(dto) => Ok((dto, SaveKind::ConflictedCopy)),
            Err(reason) => {
                tracing::info!(
                    target: "audit",
                    event = "file.conflicted_copy_refused",
                    reason = reason,
                    caller_id = %caller_id,
                    file_id = %file_id,
                    "👮🏻‍♂️ stale update could not be kept as a conflicted copy; answering 412",
                );
                Err(stale)
            }
        }
    }

    /// Keep content that could NOT be written over `file_id` (the door
    /// already found its precondition stale, e.g. a WebDAV `If-Match`
    /// that no longer holds) as a conflicted copy next to the file.
    ///
    /// Needs what the refused write needed, `Update` on the file, plus
    /// `Create` on its folder and room in its quotas. When the copy
    /// cannot be stored the answer is the 412 the door would have given
    /// without the option. Consumes `blob`'s reference on every path.
    pub async fn save_stale_as_conflicted_copy_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        blob: StoredBlob,
        source_modified_at: Option<i64>,
        actor: &str,
    ) -> Result<FileDto, DomainError> {
        let Some(authz) = &self.authorization else {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(DomainError::internal_error(
                "FileUpload",
                "conflicted copy requested without authorization engine wired",
            ));
        };
        let Ok(file_uuid) = Uuid::parse_str(file_id) else {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(DomainError::not_found("File", file_id.to_string()));
        };
        if let Err(e) = authz
            .require(
                Subject::User(caller_id),
                Permission::Update,
                Resource::File(file_uuid),
            )
            .await
        {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(e);
        }
        self.save_conflicted_copy(
            caller_id,
            file_id,
            &blob.hash,
            blob.size,
            source_modified_at,
            actor,
        )
        .await
        .map_err(|reason| {
            tracing::info!(
                target: "audit",
                event = "file.conflicted_copy_refused",
                reason = reason,
                caller_id = %caller_id,
                file_id = %file_id,
                "👮🏻‍♂️ stale update could not be kept as a conflicted copy; answering 412",
            );
            DomainError::precondition_failed("File", "content was modified concurrently")
        })
    }

    /// The fallback half of
    /// [`Self::update_file_content_resolving_with_perms`]. Owns one
    /// reference on `hash` and releases it on every refusal. `Err` is the
    /// audit reason.
    async fn save_conflicted_copy(
        &self,
        caller_id: Uuid,
        file_id: &str,
        hash: &str,
        size: u64,
        source_modified_at: Option<i64>,
        actor: &str,
    ) -> Result<FileDto, &'static str> {
        let refuse = |reason: &'static str| async move {
            self.file_write.release_uncommitted_blob(hash).await;
            Err(reason)
        };
        let (Some(authz), Some(file_read)) = (&self.authorization, &self.file_read) else {
            return refuse("not_wired").await;
        };
        let Ok(file) = file_read.get_file(file_id).await else {
            return refuse("file_gone").await;
        };
        let Some(folder_id) = file.folder_id().map(str::to_string) else {
            return refuse("file_has_no_folder").await;
        };
        let Ok(folder_uuid) = Uuid::parse_str(&folder_id) else {
            return refuse("file_has_no_folder").await;
        };
        if authz
            .require(
                Subject::User(caller_id),
                Permission::Create,
                Resource::Folder(folder_uuid),
            )
            .await
            .is_err()
        {
            return refuse("no_create_permission_on_folder").await;
        }
        if let Some(quota) = self.quota_service()
            && quota
                .check_upload_quotas_by_folder(caller_id, folder_uuid, size)
                .await
                .is_err()
        {
            return refuse("quota_exceeded").await;
        }

        let name = conflicted_copy_name(
            file.name(),
            &chrono::Utc::now().format("%Y-%m-%d").to_string(),
            actor,
        );
        let mime = file.mime_type().to_string();
        // `Rename`: a second conflicted copy on the same day by the same
        // user gets " (2)" rather than a collision.
        match self
            .create_new_file(
                name,
                Some(folder_id),
                mime,
                StoredBlob {
                    hash: hash.to_string(),
                    size,
                    is_new_blob: false,
                },
                caller_id,
                source_modified_at,
                ConflictPolicy::Rename,
            )
            .await
        {
            Ok(dto) => {
                tracing::info!(
                    target: "audit",
                    event = "file.conflicted_copy_saved",
                    reason = "base_version_changed",
                    caller_id = %caller_id,
                    file_id = %file_id,
                    copy_id = %dto.id,
                    "📝 stale update kept as a conflicted copy next to the file",
                );
                Ok(dto)
            }
            // `create_new_file` released the reference itself.
            Err(_) => Err("copy_not_stored"),
        }
    }

    /// One insert of a new file row plus everything that follows a create
    /// (usage counters, lifecycle hook, recent, live event). `Replace` is
    /// resolved by [`Self::save_new_file_resolving`] before it gets here.
    #[allow(clippy::too_many_arguments)]
    async fn create_new_file(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob: StoredBlob,
        caller_id: Uuid,
        source_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
    ) -> Result<FileDto, DomainError> {
        let file = self
            .file_write
            .save_file_with_blob_on_conflict(
                name.clone(),
                folder_id,
                content_type,
                &blob.hash,
                blob.size,
                caller_id,
                source_modified_at,
                on_conflict,
            )
            .await?;
        let dto = FileDto::from(file);
        info!(
            "📡 STREAMING UPLOAD: {} ({} bytes, ID: {})",
            dto.name, blob.size, dto.id
        );
        self.maybe_update_storage_usage(&dto, caller_id);
        if let Some(hook) = &self.file_lifecycle_hook {
            hook.on_file_created(&dto.id, &dto.content_hash, &dto.mime_type, blob.is_new_blob);
        }
        self.notify_file_accessed(caller_id, &dto.id);

        if let (Some(bus), Some(parent_folder_id)) = (&self.bus, dto.folder_id.as_deref())
            && let (Ok(parent_uuid), Ok(file_uuid)) =
                (Uuid::parse_str(parent_folder_id), Uuid::parse_str(&dto.id))
        {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            bus.publish(
                &Topic::Folder(parent_uuid),
                MessageBusEvent::FileCreated {
                    file_id: file_uuid,
                    name: dto.name.clone(),
                    parent_id: parent_uuid,
                    actor: caller_id,
                },
            );
        }

        Ok(dto)
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_file_streaming_inner(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob: StoredBlob,
        caller_id: Uuid,
        source_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
    ) -> Result<FileDto, DomainError> {
        self.save_new_file_resolving(
            name,
            folder_id,
            content_type,
            blob,
            caller_id,
            source_modified_at,
            on_conflict,
        )
        .await
        .map(|(dto, _)| dto)
    }
}

impl FileUploadUseCase for FileUploadService {
    /// Register a new file row pointing at an already-ingested blob.
    async fn upload_file_streaming(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob: StoredBlob,
        caller_id: Uuid,
        source_modified_at: Option<i64>,
    ) -> Result<FileDto, DomainError> {
        self.upload_file_streaming_inner(
            name,
            folder_id,
            content_type,
            blob,
            caller_id,
            source_modified_at,
            ConflictPolicy::Fail,
        )
        .await
    }

    async fn upload_file_streaming_on_conflict(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob: StoredBlob,
        caller_id: Uuid,
        source_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
    ) -> Result<FileDto, DomainError> {
        self.upload_file_streaming_inner(
            name,
            folder_id,
            content_type,
            blob,
            caller_id,
            source_modified_at,
            on_conflict,
        )
        .await
    }

    /// AuthZ audit #17 — `Create` on target folder is re-verified here
    /// so mid-session grant revocations take effect at finalize. When
    /// `folder_id` is `None` the write lands at drive-root; the drive
    /// resolution for that case isn't plumbed through the chunked-
    /// upload session (`UploadSession.folder_id` alone), so we fall
    /// back to the pre-audit behaviour there. That drive-root path is
    /// tracked separately as part of the D0 folder-id-walking work;
    /// closing it here would require session-scoped drive_id.
    async fn upload_file_streaming_with_perms(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob: StoredBlob,
        caller_id: Uuid,
        source_modified_at: Option<i64>,
    ) -> Result<FileDto, DomainError> {
        if let Some(fid) = folder_id.as_deref() {
            let Some(authz) = &self.authorization else {
                return Err(DomainError::internal_error(
                    "FileUpload",
                    "upload_file_streaming_with_perms called without authorization engine wired",
                ));
            };
            let folder_uuid = Uuid::parse_str(fid)
                .map_err(|_| DomainError::not_found("Folder", fid.to_string()))?;
            authz
                .require(
                    Subject::User(caller_id),
                    Permission::Create,
                    Resource::Folder(folder_uuid),
                )
                .await?;
        }

        // §9 — forward the asserted mtime instead of the `None` that used
        // to be hardcoded here. That literal was the whole chunked-path
        // gap: every finalised chunked upload got `NOW()`, silently, and a
        // client could not tell.
        self.upload_file_streaming(
            name,
            folder_id,
            content_type,
            blob,
            caller_id,
            source_modified_at,
        )
        .await
    }

    /// Swap the content of the file at `path` to an already-ingested blob,
    /// creating the file when it doesn't exist (WebDAV/NextCloud/WOPI PUT).
    ///
    /// AuthZ (post-Drive audit Round 2 fix): overwrite path requires
    /// `Update` on the target file; new-file path requires `Create`
    /// on the parent folder (or on the drive when writing at drive
    /// root). Fail-closed if the engine wasn't wired — this method
    /// is the last line of defence between a Viewer/Commenter drive
    /// member and cross-tenant PUT. See
    /// `docs/plan/authz_audit/nextcloud.md` and the sibling native
    /// `/webdav/*` handler.
    ///
    /// Quota (M2 phase E): the bytes the write adds (the growth of an
    /// overwrite, the whole size of a new file) must fit the user
    /// envelope, the drive cap and the tenant quota, or the answer is
    /// `QuotaExceeded` (507). Checked here rather than in the handlers:
    /// they asked for the user envelope alone, so a shared drive's own
    /// cap did not hold over WebDAV, and the NextCloud chunked MOVE
    /// checked nothing at all.
    #[allow(clippy::too_many_arguments)]
    async fn update_file_streaming_with_perms(
        &self,
        path: &str,
        drive_id: Uuid,
        blob: StoredBlob,
        content_type: &str,
        modified_at: Option<i64>,
        caller_id: Uuid,
        expected_hash: Option<&str>,
    ) -> Result<FileDto, DomainError> {
        // #916: owns the blob reference on every path; a refusal before the
        // write releases it here, so callers must not release it again.
        let target = match self
            .resolve_streaming_target(path, drive_id, caller_id)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                self.file_write.release_uncommitted_blob(&blob.hash).await;
                return Err(e);
            }
        };

        let additional = match &target {
            StreamingTarget::Overwrite(file) => blob.size.saturating_sub(file.size()),
            StreamingTarget::Create { .. } => blob.size,
        };
        if additional > 0
            && let Some(quota) = self.quota_service()
            && let Err(e) = quota
                .check_upload_quotas(caller_id, drive_id, additional)
                .await
        {
            self.file_write.release_uncommitted_blob(&blob.hash).await;
            return Err(e);
        }

        let (parent_id, filename) = match target {
            StreamingTarget::Overwrite(file) => {
                let old_size = file.size();
                let file_id = file.id().to_string();
                let (new_hash, updated_at) = self
                    .file_write
                    .update_file_content_with_blob(
                        &file_id,
                        &blob.hash,
                        blob.size,
                        modified_at,
                        caller_id,
                        expected_hash,
                    )
                    .await?;
                // Invalidate content cache — file content has changed.
                if let Some(cc) = &self.content_cache {
                    cc.invalidate(&file_id).await;
                }
                // Rebuild the fresh DTO from the entity already in hand plus the
                // values the UPDATE just returned — a re-read would only fetch
                // what we already know, at one extra round-trip per overwrite
                // (WebDAV sync clients overwrite constantly).
                let parts = file.into_parts();
                let updated = crate::domain::entities::file::File::with_timestamps_and_blob_hash(
                    parts.id,
                    parts.name,
                    parts.storage_path,
                    blob.size,
                    parts.mime_type,
                    parts.folder_id,
                    parts.created_at,
                    updated_at as u64,
                    new_hash,
                )
                .map_err(|e| {
                    DomainError::internal_error("FileUpload", format!("rebuild entity: {e}"))
                })?;
                let dto = FileDto::from(updated);
                self.apply_storage_usage_delta(
                    blob.size as i64 - old_size as i64,
                    &dto.folder_id,
                    caller_id,
                );
                if let Some(hook) = &self.file_lifecycle_hook {
                    hook.on_file_updated(
                        &file_id,
                        &dto.content_hash,
                        content_type,
                        WriteSource::External,
                    );
                }
                self.notify_file_accessed(caller_id, &file_id);
                return Ok(dto);
            }
            StreamingTarget::Create {
                parent_id,
                filename,
            } => (parent_id, filename),
        };

        let is_new_blob = blob.is_new_blob;
        let created = self
            .file_write
            .save_file_with_blob(
                filename,
                parent_id,
                content_type.to_string(),
                &blob.hash,
                blob.size,
                caller_id,
                // The CREATE half of this method must honour the client's
                // asserted mtime exactly as the UPDATE half above does.
                // Dropping it here meant `X-OC-Mtime` was silently ignored on
                // a NEW file — the common NextCloud-desktop case, since a
                // desktop client is usually uploading a file that already
                // existed locally with a real mtime.
                modified_at,
            )
            .await?;
        let dto = FileDto::from(created);
        self.maybe_update_storage_usage(&dto, caller_id);
        if let Some(hook) = &self.file_lifecycle_hook {
            hook.on_file_created(&dto.id, &dto.content_hash, content_type, is_new_blob);
        }
        self.notify_file_accessed(caller_id, &dto.id);
        Ok(dto)
    }
}
