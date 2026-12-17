use std::sync::Arc;

use crate::application::dtos::file_dto::FileDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::file_lifecycle::FileLifecycleHook;
use crate::application::ports::file_ports::FileManagementUseCase;
use crate::application::ports::resource_access_hook::ResourceAccessHook;
use crate::application::ports::storage_ports::{CopyFolderTreeResult, FileReadPort, FileWritePort};
use crate::application::ports::trash_ports::TrashUseCase;
use crate::application::services::external_mount_router::{MountRouter, ResolvedId};
use crate::application::services::mount_dto::{audit_mount_write, mount_file_dto, mount_parent_id};
use crate::application::services::mount_registry::MountConfig;
use crate::application::services::placement_service::{
    Replaced, cross_boundary_err, relocate_in_mount,
};
use crate::application::services::trash_service::TrashService;
use crate::common::errors::DomainError;
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::name_conflict::NameKind;
use crate::domain::services::path_service::validate_storage_name;
use crate::domain::services::placement::{Displaced, DisplacedFate, ParentChange, Relocation};
use crate::infrastructure::repositories::pg::file_blob_read_repository::FileBlobReadRepository;
use crate::infrastructure::repositories::pg::file_blob_write_repository::FileBlobWriteRepository;
use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
use crate::infrastructure::services::file_content_cache::FileContentCache;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use tracing::{error, info, warn};
use uuid::Uuid;

/// Service for file management operations (move, delete).
///
/// Blob ref_count bookkeeping on deletion is handled by the PG trigger
/// `trg_files_decrement_blob_ref` (fires on DELETE FROM storage.files).
/// This service only orchestrates trash vs. permanent delete — it never
/// touches ref_count directly.
pub struct FileManagementService {
    file_repository: Arc<FileBlobWriteRepository>,
    trash_service: Option<Arc<TrashService>>,
    content_cache: Option<Arc<FileContentCache>>,
    authz: Arc<PgAclEngine>,
    /// Lifecycle hook dispatcher — fired on file created (copy) and deleted.
    file_lifecycle_hook: Option<Arc<dyn FileLifecycleHook>>,
    /// External-mount classifier. `None` in stub/test construction → all ids
    /// are treated as native.
    mount_router: Option<Arc<MountRouter>>,
    /// Read/write access hook — fired so Recent reflects "this is the file
    /// I just copied / renamed / moved", same way the read paths surface
    /// downloads. Distinct from the lifecycle hook because lifecycle hooks
    /// don't carry the `caller_id` the recording side needs.
    resource_access_hook: Option<Arc<dyn ResourceAccessHook>>,
    /// Drive repository — used by D5's `forbid_cross_drive_move` gate
    /// on `move_file_with_perms`. Optional so stubs / test factories
    /// can build the service without wiring the full drive repo; in
    /// that case the cross-drive move check is skipped (the policy
    /// is silently off). Production DI wires it in.
    drive_repo: Option<Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>>,
    /// Storage-usage service — used to pre-check the destination
    /// drive's `used_bytes + delta ≤ quota_bytes` invariant on
    /// cross-drive MOVE, matching the pre-write check the upload path
    /// already performs. Without it, the check is silently skipped
    /// (stub/test builders); production DI wires it in.
    storage_usage:
        Option<Arc<crate::application::services::storage_usage_service::StorageUsageService>>,
    /// Message bus. When wired, delete / rename / move
    /// mutations publish their corresponding `MessageBusEvent` on
    /// `Topic::Folder(parent_id)` (both source AND destination for
    /// move) after the DB commit. `None` silently no-ops the publish
    /// path — same pattern as `bus` on FileUploadService.
    bus: Option<Arc<dyn crate::application::ports::message_bus_ports::MessageBus>>,
    /// Read repository — needed by the mutation publish path
    /// (delete / rename / move) to snapshot the file's pre-mutation
    /// parent folder BEFORE the write commits: delete removes the row,
    /// move rewrites `folder_id`. Without it we couldn't publish on
    /// the correct `Topic::Folder(parent)` (delete) or fan out on the
    /// source-side folder (move). Optional so stubs stay minimal; when
    /// unwired, the affected publishes silently no-op.
    file_read: Option<Arc<FileBlobReadRepository>>,
    /// Collab session service — used by [`delete_and_cleanup_with_perms`]
    /// to evict live collaborative sessions on the file BEFORE the row
    /// is trashed / dropped, so attached editors see an `rt.revoked`
    /// frame with `reason: "resource_deleted"` instead of a silent
    /// channel drop.
    ///
    /// Wired via [`Self::set_collab_session_service`] AFTER the service
    /// is built and shared (already behind an `Arc`) because the collab
    /// service is constructed later in the DI graph than this one; the
    /// interior `OnceLock` gives us "assign exactly once at boot" without
    /// making the service mutable. Empty when the collab feature is off,
    /// which is a silent no-op inside the delete path.
    collab_session_service: std::sync::OnceLock<
        Arc<crate::application::services::collab_session_service::CollabSessionService>,
    >,
}

impl FileManagementService {
    /// Creates a FileManagementService with a trash service, content cache
    /// and the ReBAC authorization engine. File/folder owner lookups (used
    /// for owner short-circuit inside the engine) are now the engine's
    /// responsibility — this service no longer holds direct repo references
    /// for ownership.
    pub fn with_trash(
        file_repository: Arc<FileBlobWriteRepository>,
        trash_service: Option<Arc<TrashService>>,
        file_read: Option<Arc<FileBlobReadRepository>>,
        _folder_repo: Option<Arc<FolderDbRepository>>,
        content_cache: Option<Arc<FileContentCache>>,
        authz: Arc<PgAclEngine>,
    ) -> Self {
        Self {
            file_repository,
            trash_service,
            content_cache,
            authz,
            file_lifecycle_hook: None,
            mount_router: None,
            resource_access_hook: None,
            drive_repo: None,
            storage_usage: None,
            bus: None,
            file_read,
            collab_session_service: std::sync::OnceLock::new(),
        }
    }

    /// Wire the message bus. When set, delete / rename / move
    /// mutations publish on the affected folder topics after commit.
    pub fn with_message_bus(
        mut self,
        bus: Arc<dyn crate::application::ports::message_bus_ports::MessageBus>,
    ) -> Self {
        self.bus = Some(bus);
        self
    }

    /// Wire the collab session service. Late-bound via `OnceLock`
    /// because the collab service is built later in the DI graph than
    /// `FileManagementService`; a second call after the first is
    /// silently ignored (idempotent boot). When unset, the delete
    /// path's collab eviction hook is a no-op — which is the correct
    /// behaviour with the collab feature off.
    pub fn set_collab_session_service(
        &self,
        collab: Arc<crate::application::services::collab_session_service::CollabSessionService>,
    ) {
        let _ = self.collab_session_service.set(collab);
    }

    /// Sets the lifecycle hook dispatcher (thumbnails, audio metadata, …).
    pub fn with_file_lifecycle_hook(mut self, hook: Arc<dyn FileLifecycleHook>) -> Self {
        self.file_lifecycle_hook = Some(hook);
        self
    }

    /// Injects the external-mount classifier so file mutations can branch
    /// `ext:` ids to the provider.
    pub fn with_mount_router(mut self, router: Arc<MountRouter>) -> Self {
        self.mount_router = Some(router);
        self
    }

    /// Classify an id via the mount router (if configured). Returns `Regular`
    /// when no router is wired.
    fn classify(&self, id: &str) -> ResolvedId {
        match &self.mount_router {
            Some(r) => r.classify(id),
            None => ResolvedId::Regular,
        }
    }

    /// Authorize a mutation inside a mount (gates on the mount-root folder).
    async fn require_mount_perm(
        &self,
        cfg: &MountConfig,
        perm: Permission,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        self.authz
            .require(
                Subject::User(caller_id),
                perm,
                Resource::Folder(cfg.mount_id),
            )
            .await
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

    /// Wires the drive repository, enabling D5 `forbid_cross_drive_move`
    /// enforcement on `move_file_with_perms`. Without it, the gate is
    /// silently skipped.
    pub fn with_drive_repo(
        mut self,
        drive_repo: Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
    ) -> Self {
        self.drive_repo = Some(drive_repo);
        self
    }

    /// Wires the storage-usage service so `move_file_with_perms` can
    /// pre-check the destination drive's quota on cross-drive moves.
    pub fn with_storage_usage(
        mut self,
        storage_usage: Arc<
            crate::application::services::storage_usage_service::StorageUsageService,
        >,
    ) -> Self {
        self.storage_usage = Some(storage_usage);
        self
    }

    /// Snapshot the (uuid, name, parent-folder-uuid) of a file BEFORE
    /// a mutation, so the message-bus publish path has a stable
    /// `Topic::Folder(parent)` to address even after the write commits
    /// (delete removes the row; move rewrites `folder_id`).
    ///
    /// Returns `None` when:
    /// - `file_read` is unwired (stub / test builder),
    /// - the file can't be read (already gone, permission failure —
    ///   the caller is responsible for AuthZ, this is only a
    ///   best-effort snapshot),
    /// - the file is at drive-root (no parent folder, nothing to
    ///   publish on),
    /// - the id can't be parsed as a `Uuid` (mount id or malformed).
    ///
    /// All `None` paths silently skip the publish — never fail the
    /// mutation. The bus is best-effort.
    async fn snapshot_for_publish(&self, file_id: &str) -> Option<(Uuid, String, Uuid)> {
        let file_read = self.file_read.as_ref()?;
        let file = file_read.get_file(file_id).await.ok()?;
        let parts = file.into_parts();
        let file_uuid = Uuid::parse_str(&parts.id).ok()?;
        let parent_uuid = Uuid::parse_str(parts.folder_id.as_deref()?).ok()?;
        Some((file_uuid, parts.name, parent_uuid))
    }

    /// Publish `FileDeleted` on the file's parent folder topic. Called
    /// by both the trash and permanent-delete paths so subscribers see
    /// one event regardless of which happened. Silent no-op when the
    /// bus isn't wired or the pre-mutation snapshot failed (drive-root
    /// file, mount, unwired `file_read`).
    fn publish_file_deleted(&self, caller_id: Uuid, snapshot: Option<(Uuid, String, Uuid)>) {
        if let (Some(bus), Some((file_uuid, _name, parent_uuid))) = (&self.bus, snapshot) {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            bus.publish(
                &Topic::Folder(parent_uuid),
                MessageBusEvent::FileDeleted {
                    file_id: file_uuid,
                    parent_id: parent_uuid,
                    actor: caller_id,
                },
            );
        }
    }

    /// Engine check for a file resource. Parses the id into a `Uuid` and
    /// requires the specified permission.
    async fn require_file_perm(
        &self,
        file_id: &str,
        perm: Permission,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        let uuid = Uuid::parse_str(file_id).map_err(|_| DomainError::not_found("File", file_id))?;
        self.authz
            .require(Subject::User(caller_id), perm, Resource::File(uuid))
            .await
    }

    /// Engine check for a target folder. `None` is allowed (root namespace,
    /// implicitly owned by the caller).
    async fn require_target_folder_perm(
        &self,
        folder_id: Option<&str>,
        perm: Permission,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        let Some(target) = folder_id else {
            return Ok(());
        };
        let uuid = Uuid::parse_str(target).map_err(|_| DomainError::not_found("Folder", target))?;
        self.authz
            .require(Subject::User(caller_id), perm, Resource::Folder(uuid))
            .await
    }

    /// What happens to an item that a move or copy replaces.
    pub(crate) fn displaced_fate(&self) -> DisplacedFate {
        if self.trash_service.is_some() {
            DisplacedFate::Trash
        } else {
            DisplacedFate::Delete
        }
    }

    /// Checks that the caller may replace this file, and remembers its spot.
    /// Changes nothing.
    pub(crate) async fn authorize_replacing(
        &self,
        file_id: &str,
        caller_id: Uuid,
        fate: DisplacedFate,
    ) -> Result<Replaced, DomainError> {
        if let ResolvedId::MountChild { cfg, node_id } = self.classify(file_id) {
            self.require_mount_perm(&cfg, Permission::Delete, caller_id)
                .await?;
            return Ok(Replaced::Mounted { cfg, node_id });
        }
        self.require_file_perm(file_id, Permission::Delete, caller_id)
            .await?;
        let (id, name, parent_id) = self
            .snapshot_for_publish(file_id)
            .await
            .ok_or_else(|| DomainError::not_found("File", file_id))?;
        Ok(Replaced::File(Displaced {
            kind: NameKind::File,
            id,
            parent_id,
            name,
            fate,
        }))
    }

    /// Everything a delete of the file does besides changing its row, once
    /// the move or copy that replaced it is committed.
    pub(crate) async fn after_replaced(&self, displaced: &Displaced, caller_id: Uuid) {
        let id = displaced.id.to_string();
        self.evict_editors(displaced.id).await;
        if let Some(cc) = &self.content_cache {
            cc.invalidate(&id).await;
        }
        if displaced.fate == DisplacedFate::Delete
            && let Some(hook) = &self.file_lifecycle_hook
        {
            hook.on_file_deleted(&id);
        }
        self.publish_file_deleted(
            caller_id,
            Some((displaced.id, displaced.name.clone(), displaced.parent_id)),
        );
    }

    /// Ends any live collaborative session on a file that leaves the user's
    /// editing surface — attached editors get an `rt.revoked` frame with
    /// `reason: "resource_deleted"` so their UI transitions to "the file was
    /// deleted" instead of "reconnecting…". Best-effort: no live session is a
    /// silent no-op.
    async fn evict_editors(&self, file_id: Uuid) {
        if let Some(collab) = self.collab_session_service.get() {
            collab
                .evict_sessions_for_file(file_id, "resource_deleted")
                .await;
        }
    }

    /// Cross-drive gates of a move, run before anything changes: the D5
    /// `forbid_cross_drive_move` policy and the destination drive's quota.
    /// Returns (source drive, destination drive) when they differ. Silently
    /// skipped if the drive repo isn't wired (stub builders).
    async fn check_cross_drive_move(
        &self,
        file_id: Uuid,
        target_folder_id: Uuid,
        caller_id: Uuid,
    ) -> Result<Option<(Uuid, Uuid)>, DomainError> {
        let Some(drive_repo) = &self.drive_repo else {
            return Ok(None);
        };
        // Independent point reads — overlapped so the pre-move drive
        // resolution pays one round-trip, not two (ROUND10).
        let (src_res, dst_res) = tokio::join!(
            drive_repo.get_drive_id_and_policies_for_file(file_id),
            drive_repo.drive_id_for_folder(target_folder_id),
        );
        let (src_drive_id, src_policies) = src_res.map_err(|e| {
            DomainError::internal_error("Drive", format!("source drive lookup: {e:?}"))
        })?;
        let dst_drive_id = dst_res.map_err(|e| {
            DomainError::internal_error("Drive", format!("destination drive lookup: {e:?}"))
        })?;
        if src_drive_id == dst_drive_id {
            return Ok(None);
        }
        src_policies.refuse_cross_drive_move(
            crate::domain::entities::drive::CrossDriveMoveGateContext {
                caller_id,
                resource_type: "file",
                resource_id: file_id,
                src_drive_id,
                dst_drive_id,
            },
        )?;
        // Destination drive quota: same pre-write check the upload path
        // already runs (`file_upload_service.rs` `check_storage_quota`),
        // applied here so a caller can't sneak content past the drive cap
        // via MOVE. Denial → `DomainError::QuotaExceeded` → 507
        // Insufficient Storage. Skipped when `storage_usage` isn't wired
        // (stub builders) — same shape as the upload path's skip semantics.
        if let Some(storage_usage) = &self.storage_usage
            && let Some(size_bytes) = storage_usage.file_bytes(file_id).await?
            && let Ok(size_u64) = u64::try_from(size_bytes)
        {
            storage_usage
                .check_drive_quota(dst_drive_id, size_u64)
                .await?;
        }
        Ok(Some((src_drive_id, dst_drive_id)))
    }

    /// The one way a file changes its folder, its name, or both — REST move
    /// and rename, batch move and every DAV MOVE end here. `replaced` gives
    /// up its spot in the same transaction.
    ///
    /// Needs `Update` on the file, plus `Create` on the target folder unless
    /// the file is already in it.
    pub(crate) async fn relocate_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        to: Relocation,
        replaced: Option<&Replaced>,
    ) -> Result<FileDto, DomainError> {
        if let Some(name) = to.name.as_deref()
            && let Err(reason) = validate_storage_name(name)
        {
            return Err(DomainError::validation_error(format!(
                "Invalid file name '{name}': {reason}"
            )));
        }

        // External mount: moves stay within one mount; cross-backend is forbidden.
        match self.classify(file_id) {
            ResolvedId::Regular => {
                if let ParentChange::To(Some(dst)) = &to.parent
                    && !matches!(self.classify(dst), ResolvedId::Regular)
                {
                    return Err(cross_boundary_err());
                }
            }
            ResolvedId::MountRoot { .. } => return Err(DomainError::not_found("File", file_id)),
            ResolvedId::MountChild { cfg, node_id } => {
                let router = self
                    .mount_router
                    .as_ref()
                    .ok_or_else(|| DomainError::not_found("File", file_id))?;
                let replace = replaced.is_some();
                let stat =
                    relocate_in_mount(&self.authz, router, &cfg, &node_id, caller_id, &to, replace)
                        .await?;
                let parent = mount_parent_id(&cfg, stat.node_id.as_str());
                return Ok(mount_file_dto(&cfg, &parent, &stat));
            }
        }
        let displaced = Replaced::stored(replaced)?;

        self.require_file_perm(file_id, Permission::Update, caller_id)
            .await?;

        // Snapshot name and parent BEFORE the write — afterwards the row
        // reflects the destination, so we'd lose the from-side for the
        // fan-out.
        let source = self.snapshot_for_publish(file_id).await;

        let mut cross_drive: Option<(Uuid, Uuid)> = None;
        if let ParentChange::To(Some(target)) = &to.parent {
            let file_uuid =
                Uuid::parse_str(file_id).map_err(|_| DomainError::not_found("File", file_id))?;
            let target_uuid = Uuid::parse_str(target)
                .map_err(|_| DomainError::not_found("Folder", target.as_str()))?;
            let stays = source
                .as_ref()
                .is_some_and(|(_, _, parent_uuid)| *parent_uuid == target_uuid);
            if !stays {
                self.require_target_folder_perm(Some(target), Permission::Create, caller_id)
                    .await?;
                cross_drive = self
                    .check_cross_drive_move(file_uuid, target_uuid, caller_id)
                    .await?;
            }
        }

        let file = self
            .file_repository
            .relocate_file(file_id, &to, displaced, caller_id)
            .await
            .inspect_err(|e| error!("Error relocating file (ID: {file_id}) to {to:?}: {e}"))?;
        info!(
            "File relocated: {} (ID: {}) in folder: {:?}",
            file.name(),
            file.id(),
            file.folder_id()
        );
        let dto = FileDto::from(file);

        // Bus publish AFTER commit. Silent no-op when the bus isn't wired,
        // the snapshot failed, or there is no folder topic to publish on.
        if let (Some(bus), Some((file_uuid, old_name, source_uuid)), Some(dest_str)) =
            (&self.bus, source, dto.folder_id.as_deref())
            && let Ok(dest_uuid) = Uuid::parse_str(dest_str)
        {
            use crate::application::ports::message_bus_ports::{MessageBusEvent, Topic};
            if source_uuid != dest_uuid {
                // Fan-out on BOTH folder topics: subscribers to the source
                // see the file "gone" from their view, subscribers to the
                // destination see it "appear". Either sees the event exactly
                // once because they're only subscribed to one of the two.
                let event = MessageBusEvent::FileMoved {
                    file_id: file_uuid,
                    name: dto.name.clone(),
                    from: source_uuid,
                    to: dest_uuid,
                    actor: caller_id,
                };
                bus.publish(&Topic::Folder(source_uuid), event.clone());
                bus.publish(&Topic::Folder(dest_uuid), event);
            } else if to.name.is_some() {
                bus.publish(
                    &Topic::Folder(dest_uuid),
                    MessageBusEvent::FileRenamed {
                        file_id: file_uuid,
                        old_name,
                        new_name: dto.name.clone(),
                        parent_id: dest_uuid,
                        actor: caller_id,
                    },
                );
            }
        }

        if let Some((src_drive_id, dst_drive_id)) = cross_drive {
            // Cross-drive move invalidates the file's `owner_cache` entry
            // in the authz engine — the cache assumed drive_id stability
            // that no longer holds. Without this call the drive-role
            // precheck at `check_inner` steers to the (stale) source
            // drive and legitimate Delete/Update by a destination-drive
            // role-holder returns 404 for up to the cache TTL.
            if let Ok(file_uuid) = Uuid::parse_str(file_id) {
                self.authz
                    .invalidate_owner_cache_for_resource(Resource::File(file_uuid))
                    .await;
            }
            // D6 §11 audit: emit only when the move actually crossed a
            // drive boundary. Same-drive moves are too noisy to audit at
            // info — operators care about the cross-drive case for
            // exfiltration / quota tracking.
            tracing::info!(
                target: "audit",
                event = "resource.moved_between_drives",
                resource_type = "file",
                resource_id = %dto.id,
                src_drive_id = %src_drive_id,
                dst_drive_id = %dst_drive_id,
                by = %caller_id,
                "📦 file moved between drives",
            );
        }
        Ok(dto)
    }

    /// Neither end of a copy may be in an external mount: the new row would
    /// be hidden behind the mount, or there is no row to copy from.
    fn require_stored(&self, ids: [Option<&str>; 2]) -> Result<(), DomainError> {
        if ids
            .into_iter()
            .flatten()
            .any(|id| !matches!(self.classify(id), ResolvedId::Regular))
        {
            return Err(cross_boundary_err());
        }
        Ok(())
    }

    /// Copies a file. `replaced` gives up its spot in the same transaction.
    pub(crate) async fn copy_file_onto_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        target_folder_id: Option<String>,
        new_name: Option<String>,
        replaced: Option<&Replaced>,
    ) -> Result<FileDto, DomainError> {
        if let Some(name) = new_name.as_deref()
            && let Err(reason) = validate_storage_name(name)
        {
            return Err(DomainError::validation_error(format!(
                "Invalid file name '{name}': {reason}"
            )));
        }
        self.require_stored([Some(file_id), target_folder_id.as_deref()])?;
        let displaced = Replaced::stored(replaced)?;

        // Copy = Read on the source file + Create on the target folder.
        self.require_file_perm(file_id, Permission::Read, caller_id)
            .await?;
        self.require_target_folder_perm(target_folder_id.as_deref(), Permission::Create, caller_id)
            .await?;

        // Destination drive quota: COPY creates a new file row that
        // counts against the destination drive's `used_bytes` even
        // though blob dedup means no new bytes hit the store. Same
        // pre-flight shape the delta-upload path already uses.
        // Skipped when `storage_usage` isn't wired (stub builders) or
        // `target_folder_id` is None (root namespace — same-drive
        // semantics inherit the source's cap coverage). Denial →
        // `QuotaExceeded` → 507.
        if let (Some(storage_usage), Some(target_folder)) =
            (&self.storage_usage, target_folder_id.as_deref())
        {
            let file_uuid =
                Uuid::parse_str(file_id).map_err(|_| DomainError::not_found("File", file_id))?;
            let target_folder_uuid = Uuid::parse_str(target_folder)
                .map_err(|_| DomainError::not_found("Folder", target_folder))?;
            if let Some(size_bytes) = storage_usage.file_bytes(file_uuid).await?
                && let Ok(size_u64) = u64::try_from(size_bytes)
            {
                storage_usage
                    .check_drive_quota_by_folder(target_folder_uuid, size_u64)
                    .await?;
            }
        }

        info!("Copying file with ID: {file_id} to folder: {target_folder_id:?} as {new_name:?}");
        let copied_file = self
            .file_repository
            .copy_file(
                file_id,
                target_folder_id,
                new_name.as_deref(),
                displaced,
                caller_id,
            )
            .await
            .inspect_err(|e| error!("Error copying file (ID: {file_id}): {e}"))?;
        info!(
            "File copied successfully: {} (ID: {}) to folder: {:?}",
            copied_file.name(),
            copied_file.id(),
            copied_file.folder_id()
        );

        let dto = FileDto::from(copied_file);
        if let Some(hook) = &self.file_lifecycle_hook {
            hook.on_file_copied(&dto.id, &dto.content_hash, &dto.mime_type, file_id);
        }
        // The caller just spawned a fresh file — show it in their Recent
        // list. The source file isn't recorded; only the visible target.
        self.notify_file_accessed(caller_id, &dto.id);
        Ok(dto)
    }

    /// Copies a folder with everything in it. `replaced` gives up its spot in
    /// the same transaction.
    pub(crate) async fn copy_folder_onto_with_perms(
        &self,
        source_folder_id: &str,
        caller_id: Uuid,
        target_parent_id: Option<String>,
        dest_name: Option<String>,
        replaced: Option<&Replaced>,
    ) -> Result<CopyFolderTreeResult, DomainError> {
        self.require_stored([Some(source_folder_id), target_parent_id.as_deref()])?;
        let displaced = Replaced::stored(replaced)?;

        // copy_folder_tree = Read on the source folder + Create on the target parent.
        self.require_target_folder_perm(Some(source_folder_id), Permission::Read, caller_id)
            .await?;
        self.require_target_folder_perm(target_parent_id.as_deref(), Permission::Create, caller_id)
            .await?;

        // Destination drive quota: sum the subtree's non-trashed files
        // and refuse if the destination couldn't hold them. Skipped
        // when `storage_usage` isn't wired or the target is root
        // (same rationale as `copy_file_onto_with_perms`).
        if let (Some(storage_usage), Some(target_parent)) =
            (&self.storage_usage, target_parent_id.as_deref())
        {
            let source_uuid = Uuid::parse_str(source_folder_id)
                .map_err(|_| DomainError::not_found("Folder", source_folder_id))?;
            let target_parent_uuid = Uuid::parse_str(target_parent)
                .map_err(|_| DomainError::not_found("Folder", target_parent))?;
            let subtree_bytes = storage_usage.folder_subtree_bytes(source_uuid).await?;
            if let Ok(subtree_u64) = u64::try_from(subtree_bytes) {
                storage_usage
                    .check_drive_quota_by_folder(target_parent_uuid, subtree_u64)
                    .await?;
            }
        }

        info!(
            "Copying folder tree: source={source_folder_id}, target_parent={target_parent_id:?}, \
             dest_name={dest_name:?}"
        );
        let result = self
            .file_repository
            .copy_folder_tree(
                source_folder_id,
                target_parent_id,
                dest_name,
                displaced,
                caller_id,
            )
            .await
            .inspect_err(|e| {
                error!("Error copying folder tree (source: {source_folder_id}): {e}")
            })?;
        info!(
            "Folder tree copied: {} folders, {} files (new root: {})",
            result.folders_copied, result.files_copied, result.new_root_folder_id
        );
        Ok(result)
    }

    async fn delete_file(&self, id: &str) -> Result<(), DomainError> {
        warn!("Permanently deleting file: {}", id);
        self.file_repository.delete_file(id).await?;
        if let Some(cc) = &self.content_cache {
            cc.invalidate(id).await;
        }
        if let Some(hook) = &self.file_lifecycle_hook {
            hook.on_file_deleted(id);
        }
        info!("File permanently deleted: {}", id);
        Ok(())
    }
}

impl FileManagementUseCase for FileManagementService {
    async fn require_permission(
        &self,
        callers: &[Subject],
        permission: Permission,
        file_id: &str,
    ) -> Result<Subject, DomainError> {
        // `ext:` mount children authorise against the mount-root folder grant
        // (#793): parsing them as UUIDs turned every REST precheck on a file
        // inside a mount — download, thumbnail, metadata — into NotFound
        // before the handler's mount branch could run.
        let resource = match &self.mount_router {
            Some(router) => router.file_authz_resource(file_id),
            None => Uuid::parse_str(file_id).ok().map(Resource::File),
        }
        .ok_or_else(|| DomainError::not_found("File", file_id))?;
        self.authz.require_any(callers, permission, resource).await
    }

    async fn move_file_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        folder_id: Option<String>,
    ) -> Result<FileDto, DomainError> {
        self.relocate_with_perms(file_id, caller_id, Relocation::to_folder(folder_id), None)
            .await
    }

    async fn copy_file_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        target_folder_id: Option<String>,
        new_name: Option<String>,
    ) -> Result<FileDto, DomainError> {
        self.copy_file_onto_with_perms(file_id, caller_id, target_folder_id, new_name, None)
            .await
    }

    async fn rename_file_with_perms(
        &self,
        file_id: &str,
        caller_id: Uuid,
        new_name: &str,
    ) -> Result<FileDto, DomainError> {
        self.relocate_with_perms(file_id, caller_id, Relocation::renamed(new_name), None)
            .await
    }

    async fn delete_file_with_perms(&self, id: &str, caller_id: Uuid) -> Result<(), DomainError> {
        if let ResolvedId::MountChild { cfg, node_id } = self.classify(id) {
            self.require_mount_perm(&cfg, Permission::Delete, caller_id)
                .await?;
            cfg.provider.delete(&node_id).await?;
            audit_mount_write("delete", &cfg, caller_id, node_id.as_str());
            return Ok(());
        }
        self.require_file_perm(id, Permission::Delete, caller_id)
            .await?;

        // Snapshot the pre-delete parent so the publish path has a
        // `Topic::Folder(parent)` to address — the row is gone by the
        // time `delete_file` returns.
        let snapshot = self.snapshot_for_publish(id).await;

        self.delete_file(id).await?;
        self.publish_file_deleted(caller_id, snapshot);
        Ok(())
    }

    /// Smart delete: trash-first with dedup reference cleanup.
    ///
    /// Blob ref_count bookkeeping is handled entirely by the PG trigger
    /// `trg_files_decrement_blob_ref` which fires on DELETE FROM storage.files.
    /// We do NOT decrement here — trashing is a soft-delete (UPDATE, not DELETE)
    /// so the blob must remain referenced until the file is permanently deleted.
    async fn delete_and_cleanup_with_perms(
        &self,
        id: &str,
        caller_id: Uuid,
    ) -> Result<bool, DomainError> {
        // External mount: permanent provider delete (mounts have no trash).
        if let ResolvedId::MountChild { cfg, node_id } = self.classify(id) {
            self.require_mount_perm(&cfg, Permission::Delete, caller_id)
                .await?;
            cfg.provider.delete(&node_id).await?;
            audit_mount_write("delete", &cfg, caller_id, node_id.as_str());
            return Ok(false); // permanently deleted (no trash)
        }

        self.require_file_perm(id, Permission::Delete, caller_id)
            .await?;

        // Snapshot the pre-mutation parent so both the trash and the
        // fallback permanent-delete path can publish `FileDeleted` on
        // the right folder topic. Trash leaves the row in place but
        // `is_trashed=TRUE` makes it disappear from folder listings —
        // subscribers should see the same "gone from this folder"
        // event either way.
        let snapshot = self.snapshot_for_publish(id).await;

        // Evict any live collaborative session BEFORE mutating the row,
        // whether the delete lands in trash (soft) or as a permanent drop
        // (fallback). An unparseable id is impossible here
        // (require_file_perm just accepted it).
        if let Ok(file_uuid) = Uuid::parse_str(id) {
            self.evict_editors(file_uuid).await;
        }

        // Step 1: Try trash (soft delete — file row stays, blob stays referenced)
        if let Some(trash) = &self.trash_service {
            info!("Moving file to trash: {}", id);
            match trash.move_to_trash(id, "file", caller_id).await {
                Ok(_) => {
                    info!("File successfully moved to trash: {}", id);
                    // Invalidate content cache — trashed files must not be served.
                    if let Some(cc) = &self.content_cache {
                        cc.invalidate(id).await;
                    }
                    // Do NOT decrement blob ref here — the file row still exists
                    // (is_trashed = TRUE). The trigger will decrement when the
                    // row is actually DELETEd during trash emptying.
                    self.publish_file_deleted(caller_id, snapshot);
                    return Ok(true); // trashed
                }
                Err(err) => {
                    error!("Could not move file to trash: {:?}", err);
                    warn!("Falling back to permanent delete");
                    // fall through
                }
            }
        } else {
            warn!("Trash service not available, using permanent delete");
        }

        // Step 2: Permanent delete — trigger handles blob ref_count

        self.delete_file(id).await?;
        self.publish_file_deleted(caller_id, snapshot);
        Ok(false) // permanently deleted
    }

    async fn copy_folder_tree_with_perms(
        &self,
        source_folder_id: &str,
        caller_id: Uuid,
        target_parent_id: Option<String>,
        dest_name: Option<String>,
    ) -> Result<CopyFolderTreeResult, DomainError> {
        self.copy_folder_onto_with_perms(
            source_folder_id,
            caller_id,
            target_parent_id,
            dest_name,
            None,
        )
        .await
    }
}
