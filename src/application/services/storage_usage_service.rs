use crate::application::ports::storage_ports::StorageUsagePort;
use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::infrastructure::repositories::pg::UserPgRepository;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::{debug, error, info};
use uuid::Uuid;

/**
 * Service for managing and updating user storage usage statistics.
 *
 * This service is responsible for calculating how much storage each user
 * is using and updating this information in the user records.
 *
 * Storage usage is calculated directly from the `storage.files` table
 * by summing file sizes for each user (using the `user_id` column).
 */
/// Fused quota-gate row: `(user_used, user_quota, drive_used, drive_quota,
/// drive_id)` followed by [`TenantCapCols`] — see
/// [`StorageUsageService::check_upload_quotas`]. `drive_id` is `None`
/// when the drive (or the folder naming it) does not exist.
type QuotaPairRow = (
    i64,
    i64,
    Option<i64>,
    Option<i64>,
    Option<Uuid>,
    Option<Uuid>,
    Option<i64>,
    Option<i64>,
);

/// A user-envelope verdict's inputs: `(user_id, used, quota)`.
type EnvelopeCols = (Uuid, i64, i64);
/// A drive-cap verdict's inputs: `(drive_id, used, quota)`.
type DriveCapCols = (Uuid, i64, Option<i64>);

/// The tenant-quota columns every gate query appends:
/// `(tenant_id, tenant_current_bytes, tenant_quota_bytes)`, all NULL for
/// a tenant without a quota (it has no `storage.tenant_usage` row, and
/// `auth.tenants` is joined through that row, so such a tenant costs one
/// index probe). See `docs/architecture/storage-quotas.md` § Tenant quota.
type TenantCapCols = (Option<Uuid>, Option<i64>, Option<i64>);

/// SQL appended to a gate query whose user or drive row is aliased
/// `$owner`: the joins that produce [`TenantCapCols`]. Current content
/// only — `used_bytes - version_bytes` — because history only ever
/// occupies free space: versions are pruned to make room, never counted
/// against a new write.
macro_rules! tenant_cap_sql {
    (cols) => {
        "tu.tenant_id, tu.used_bytes - tu.version_bytes, t.storage_quota_bytes"
    };
    (joins $owner:literal) => {
        concat!(
            " LEFT JOIN storage.tenant_usage tu ON tu.tenant_id = ",
            $owner,
            ".tenant_id LEFT JOIN auth.tenants t ON t.id = tu.tenant_id "
        )
    };
}

pub struct StorageUsageService {
    pool: Arc<PgPool>,
    user_repository: Arc<UserPgRepository>,
    /// Optional so DI can wire it lazily and older test constructors
    /// keep compiling. When `Some`, every write path that mutates
    /// `drives.used_bytes` or `users.storage_used_bytes` invalidates
    /// the drive lookup caches so `GET /api/drives` reflects the new
    /// usage on the next call (see the invalidation calls in the
    /// delta / sweep methods below).
    drive_repo: Option<Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>>,
}

impl StorageUsageService {
    /// Creates a new storage usage service
    pub fn new(pool: Arc<PgPool>, user_repository: Arc<UserPgRepository>) -> Self {
        Self {
            pool,
            user_repository,
            drive_repo: None,
        }
    }

    /// Wires the drive repository used for cache-invalidation-on-write.
    /// Production DI calls this in `common::di`; tests without a real
    /// drive repo leave it `None` and the invalidation calls no-op.
    pub fn with_drive_repo(
        mut self,
        drive_repo: Arc<dyn crate::domain::repositories::drive_repository::DriveRepository>,
    ) -> Self {
        self.drive_repo = Some(drive_repo);
        self
    }

    /// Drop the per-caller readable-drive listing cache and the
    /// per-user default-drive cache so `GET /api/drives` and the
    /// WebDAV / NextCloud / WOPI drive-lookup paths re-read fresh
    /// values.
    ///
    /// **Called only from the reconciliation sweep**, not from the
    /// hot-path `add_drive_storage_usage_delta*` methods. The design
    /// (Ed's call, 2026-07-17): keep the cache useful under active
    /// upload load — per-mutation invalidation would nuke the cache
    /// on every file upload, defeating the point. `used_bytes` on
    /// `GET /api/drives` therefore lags by up to the cache TTL (30 s),
    /// which matches the sibling caches' accepted UX phantom for
    /// drive-name staleness. Tests / operators that need immediate
    /// freshness call `POST /api/admin/jobs/usage_reconcile/trigger`,
    /// which runs `update_all_drives_storage_usage` → this method.
    ///
    /// Security posture unaffected: `check_drive_quota` reads
    /// directly from SQL, bypassing the cache entirely, so quota
    /// enforcement is honest regardless of listing staleness.
    fn invalidate_drive_lookup_caches(&self) {
        if let Some(repo) = &self.drive_repo {
            repo.invalidate_readable_all();
            repo.invalidate_default_drive_all();
        }
    }

    /// Recalculates and stores one user's usage in a single statement.
    ///
    /// The correlated `SUM(size)` over the user's non-trashed files is
    /// O(number of files) but runs as an index-only scan on the
    /// `idx_files_user_size_active` covering partial index. One round-trip
    /// (was three: user lookup + SUM + UPDATE). NOT called on the request
    /// path — only by the per-upload background update and the sweep.
    pub async fn update_user_storage_usage(&self, user_id: Uuid) -> Result<i64, DomainError> {
        // User envelope = SUM of `drives.used_bytes` across personal
        // drives owned by the user (see `docs/plan/drive.md` §7). Shared
        // drives don't count. Ownership is canonical via `role_grants`.
        let total_usage: Option<i64> = sqlx::query_scalar(
            r#"
            UPDATE auth.users u
               SET storage_used_bytes = COALESCE((
                       SELECT SUM(d.used_bytes)::bigint
                         FROM storage.drives      d
                         JOIN storage.role_grants g
                           ON g.resource_type = 'drive'
                          AND g.resource_id   = d.id
                          AND g.role          = 'owner'
                          AND g.subject_type  = 'user'
                          AND g.subject_id    = u.id
                        WHERE d.kind = 'personal'), 0)
             WHERE u.id = $1
            RETURNING u.storage_used_bytes
            "#,
        )
        .bind(user_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("Failed to update usage: {e}"))
        })?;

        let total_usage = total_usage
            .ok_or_else(|| DomainError::not_found("User", format!("User ID: {user_id}")))?;

        debug!(
            "Updated storage usage for user {} to {} bytes",
            user_id, total_usage
        );

        Ok(total_usage)
    }

    /// Same as [`Self::update_user_storage_usage`], keyed by username.
    ///
    /// Lowercases input before bind — same rule as
    /// `UserRepository::get_user_by_username`. Usernames are canonical
    /// (lowercase) in the DB post-migration; callers may pass any case.
    /// See `docs/plan/username-lowercase.md`.
    pub async fn update_user_storage_usage_by_username(
        &self,
        username: &str,
    ) -> Result<i64, DomainError> {
        let username = username.trim().to_ascii_lowercase();
        let total_usage: Option<i64> = sqlx::query_scalar(
            r#"
            UPDATE auth.users u
               SET storage_used_bytes = COALESCE((
                       SELECT SUM(d.used_bytes)::bigint
                         FROM storage.drives      d
                         JOIN storage.role_grants g
                           ON g.resource_type = 'drive'
                          AND g.resource_id   = d.id
                          AND g.role          = 'owner'
                          AND g.subject_type  = 'user'
                          AND g.subject_id    = u.id
                        WHERE d.kind = 'personal'), 0)
             WHERE u.username = $1
            RETURNING u.storage_used_bytes
            "#,
        )
        .bind(&username)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("Failed to update usage: {e}"))
        })?;

        let total_usage =
            total_usage.ok_or_else(|| DomainError::not_found("User", username.to_string()))?;

        debug!(
            "Updated storage usage for username {} to {} bytes",
            username, total_usage
        );

        Ok(total_usage)
    }

    /// Incrementally adjust one user's cached usage by `delta` bytes — O(1),
    /// the per-upload counterpart to the O(N) full recompute above. An upload
    /// adds `+size` (was a full `SUM(size)` over every file the user owns, i.e.
    /// O(N) per upload and O(N²) for a bulk upload). Deletes/trash do not
    /// decrement here (they never did); the periodic reconciliation sweep
    /// ([`StorageUsagePort::update_all_users_storage_usage`]) remains the
    /// correctness backstop for every mutation. Clamped at 0 so a late or
    /// duplicate adjustment can never drive the counter negative.
    pub async fn add_user_storage_usage_delta(
        &self,
        user_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE auth.users
                SET storage_used_bytes = GREATEST(0, storage_used_bytes + $2)
              WHERE id = $1",
        )
        .bind(user_id)
        .bind(delta)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("StorageUsage", format!("usage delta: {e}")))?;
        Ok(())
    }

    /// Conditional user-side delta: only fires when the target folder's
    /// drive is `kind='personal'`. See `docs/plan/drive.md` §7.
    ///
    /// The new quota model: `auth.users.storage_quota_bytes` is the cap on
    /// the SUM of `used_bytes` across the user's personal drives. Shared
    /// drives never count against any user envelope. The upload hot path
    /// reads `drives.kind` from the same JOIN that already runs for the
    /// drive cap check; firing this conditional delta instead of the
    /// unconditional [`Self::add_user_storage_usage_delta`] keeps the
    /// counter aligned with that envelope semantics. Idempotent + clamped
    /// at zero, same as the unconditional sibling.
    ///
    /// Implementation note: the personal-drive lookup is two indexed PK
    /// probes (folder by id, drive by id) so the personal/shared
    /// discrimination adds no real cost vs. the unconditional update.
    ///
    /// The same statement answers whether this growth took the user over
    /// their envelope. The gates admit a write that fits beside current
    /// content ([`Self::eval_caps`]), so it can: the oldest versions then
    /// give way ([`Self::settle_after_write`]).
    pub async fn add_user_storage_usage_delta_if_personal(
        &self,
        user_id: Uuid,
        folder_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        let over_envelope: Option<Uuid> = sqlx::query_scalar(
            "UPDATE auth.users u
                SET storage_used_bytes = GREATEST(0, u.storage_used_bytes + $2)
               FROM storage.folders f
               JOIN storage.drives  d ON d.id = f.drive_id
              WHERE u.id = $1
                AND f.id = $3
                AND d.kind = 'personal'
             RETURNING CASE WHEN $2 > 0
                             AND u.storage_quota_bytes > 0
                             AND u.storage_used_bytes > u.storage_quota_bytes
                        THEN d.id END",
        )
        .bind(user_id)
        .bind(delta)
        .bind(folder_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("usage delta if personal: {e}"))
        })?
        .flatten();
        if let Some(drive_id) = over_envelope {
            self.settle_after_write(drive_id).await;
        }
        Ok(())
    }

    /// Incrementally adjust one drive's cached `storage.drives.used_bytes`
    /// by `delta` bytes — same shape as
    /// [`Self::add_user_storage_usage_delta`]: single statement, no
    /// read-then-write window, `GREATEST(0, …)` clamp so a late or
    /// duplicate adjustment can never drive the counter negative.
    /// Deletes / trash do not decrement here; the periodic reconciliation
    /// sweep ([`Self::update_all_drives_storage_usage`]) remains the
    /// correctness backstop.
    pub async fn add_drive_storage_usage_delta(
        &self,
        drive_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE storage.drives
                SET used_bytes = GREATEST(0, used_bytes + $2)
              WHERE id = $1",
        )
        .bind(drive_id)
        .bind(delta)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("StorageUsage", format!("drive delta: {e}")))?;
        // Deliberate no-invalidate here — see the class doc on
        // `invalidate_drive_lookup_caches`. Delta writes lag the
        // cache by up to the TTL; the sweep is the escape hatch.
        Ok(())
    }

    /// Return the size in bytes of a single non-trashed file. `None`
    /// if the file is trashed or absent. Used by cross-drive MOVE to
    /// know how many bytes will land on the destination drive so the
    /// pre-move `check_drive_quota` call can fire.
    pub async fn file_bytes(&self, file_id: Uuid) -> Result<Option<i64>, DomainError> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT size::bigint FROM storage.files WHERE id = $1 AND NOT is_trashed",
        )
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("StorageUsage", format!("file_bytes: {e}")))?;
        Ok(row.map(|(s,)| s))
    }

    /// Sum the sizes of every non-trashed file whose parent folder is
    /// `folder_id` itself or a descendant of it via the `lpath` ltree.
    /// Used by cross-drive MOVE to know how many bytes would land on
    /// the destination drive — necessary for the pre-move
    /// `check_drive_quota` call.
    ///
    /// Returns 0 for an empty subtree AND for a non-existent
    /// `folder_id` (the JOIN silently drops); callers that need to
    /// distinguish those two cases must probe the folder separately.
    pub async fn folder_subtree_bytes(&self, folder_id: Uuid) -> Result<i64, DomainError> {
        let (bytes,): (Option<i64>,) = sqlx::query_as(
            "SELECT COALESCE(SUM(f.size), 0)::bigint
               FROM storage.files f
               JOIN storage.folders fo ON fo.id = f.folder_id
              WHERE fo.lpath <@ (SELECT lpath FROM storage.folders WHERE id = $1)
                AND NOT f.is_trashed",
        )
        .bind(folder_id)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("folder_subtree_bytes: {e}"))
        })?;
        Ok(bytes.unwrap_or(0))
    }

    /// Size + folder_id of a TRASHED file. `None` when the file does
    /// not exist OR is currently live (not trashed).
    ///
    /// Used by `trash_service::restore_item` to run the quota precheck
    /// on the restore path: we need the file's `size` (the amount
    /// about to re-count against the drive / envelope) AND its
    /// `folder_id` (the folder the restored file will land under, so
    /// the shared `check_drive_quota_by_folder` resolves the right
    /// drive). Trash doesn't move the row; `folder_id` is the
    /// pre-trash location that `restore_from_trash` reinstates
    /// (`folder_id = COALESCE(original_folder_id, folder_id)` —
    /// cascade-trashed files have `original_folder_id` NULL, so the
    /// COALESCE picks up the unchanged `folder_id`).
    pub async fn trashed_file_destination(
        &self,
        file_id: Uuid,
    ) -> Result<Option<(i64, Uuid)>, DomainError> {
        let row: Option<(i64, Uuid)> = sqlx::query_as(
            "SELECT size, folder_id FROM storage.files WHERE id = $1 AND is_trashed",
        )
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("trashed_file_destination: {e}"))
        })?;
        Ok(row)
    }

    /// Sum of file sizes that `restore_from_trash(folder_id)` would
    /// un-trash. Mirrors the WHERE clause of
    /// `folder_db_repository.rs::restore_from_trash`:
    ///
    ///   * The caller's folder, and every descendant via `lpath <@`.
    ///   * Files currently trashed (`is_trashed = TRUE`).
    ///   * Files that were cascade-trashed with the subtree
    ///     (`original_folder_id IS NULL`) — i.e. went to trash as a
    ///     side effect of their ancestor being trashed, not
    ///     independently. Independently-trashed descendants
    ///     (`original_folder_id IS NOT NULL`) stay in trash on
    ///     restore and must be excluded from the quota math so we
    ///     don't over-charge.
    ///
    /// Returns 0 for an empty subtree AND for a non-existent
    /// `folder_id` (same silent-drop semantic as
    /// [`Self::folder_subtree_bytes`]). The caller is expected to
    /// probe the folder's existence separately.
    pub async fn pending_restore_folder_subtree_bytes(
        &self,
        folder_id: Uuid,
    ) -> Result<i64, DomainError> {
        let (bytes,): (Option<i64>,) = sqlx::query_as(
            "SELECT COALESCE(SUM(f.size), 0)::bigint
               FROM storage.files f
               JOIN storage.folders fo ON fo.id = f.folder_id
              WHERE fo.lpath <@ (SELECT lpath FROM storage.folders WHERE id = $1)
                AND f.is_trashed
                AND f.original_folder_id IS NULL",
        )
        .bind(folder_id)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error(
                "StorageUsage",
                format!("pending_restore_folder_subtree_bytes: {e}"),
            )
        })?;
        Ok(bytes.unwrap_or(0))
    }

    /// Same as [`Self::add_drive_storage_usage_delta`] but resolves
    /// the drive id from a parent folder id in a single statement.
    /// Avoids a separate `SELECT drive_id FROM storage.folders` round
    /// trip at the upload hook site (where the folder id is what's
    /// naturally on the FileDto). The nested SELECT is point-lookup
    /// on the folder PK; clamp + idempotency properties are
    /// unchanged.
    pub async fn add_drive_storage_usage_delta_by_folder(
        &self,
        folder_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        // FROM-form UPDATE keeps the same join shape as
        // `check_drive_quota_by_folder` so both methods agree on
        // how a folder maps to its drive. A subquery form would
        // silently `UPDATE … WHERE id = NULL` (matching zero rows)
        // if the lookup misses; the FROM-form simply doesn't match
        // — same outcome, more conventional SQL.
        //
        // The outer SELECT answers, in the same round trip, whether this
        // growth took the drive over its own cap, or its tenant over its
        // storage quota (M2 phase B). It reads the tenant counters as of
        // the statement's start — the triggers adjust them at its end —
        // hence `+ $2`. A tenant without a quota has no `tenant_usage`
        // row: no match, no prune.
        let row: Option<(Uuid, bool, bool)> = sqlx::query_as(
            "WITH upd AS (
                 UPDATE storage.drives d
                    SET used_bytes = GREATEST(0, d.used_bytes + $2)
                   FROM storage.folders f
                  WHERE f.drive_id = d.id
                    AND f.id = $1
                 RETURNING d.id, d.tenant_id,
                           (d.quota_bytes IS NOT NULL AND d.used_bytes > d.quota_bytes) AS over_cap
             )
             SELECT upd.id,
                    $2 > 0 AND upd.over_cap,
                    $2 > 0 AND COALESCE(tu.used_bytes + $2 > t.storage_quota_bytes, FALSE)
               FROM upd
               LEFT JOIN storage.tenant_usage tu ON tu.tenant_id = upd.tenant_id
               LEFT JOIN auth.tenants t ON t.id = upd.tenant_id",
        )
        .bind(folder_id)
        .bind(delta)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("drive delta by folder: {e}"))
        })?;
        let Some((drive_id, over_cap, over_tenant)) = row else {
            return Ok(());
        };
        // The upload is in. The gates admitted it because it fits beside
        // current content ([`Self::eval_caps`]); if it took the drive past
        // its cap, the drive's oldest versions give way first, then the
        // tenant's if it is still over (they only ever occupy free space).
        if over_cap {
            self.settle_after_write(drive_id).await;
        }
        if over_tenant {
            crate::infrastructure::repositories::pg::tenant_quota_pg_repository::prune_tenant_of_drive(
                self.pool.as_ref(),
                drive_id,
            )
            .await;
        }
        // See `add_drive_storage_usage_delta` — deliberate no-invalidate.
        Ok(())
    }

    /// Recompute the running tenant's quota counters
    /// (`storage.tenant_usage`) from its drives and versions. Returns 1
    /// when they had drifted, 0 when they were right or the tenant has no
    /// quota (no counters to keep).
    pub async fn reconcile_tenant_usage(&self) -> Result<u64, DomainError> {
        let corrected: Option<bool> =
            sqlx::query_scalar("SELECT storage.tenant_usage_recompute(auth.current_tenant_id())")
                .fetch_one(self.pool.as_ref())
                .await
                .map_err(|e| {
                    DomainError::internal_error(
                        "StorageUsage",
                        format!("tenant reconciliation: {e}"),
                    )
                })?;
        Ok(u64::from(corrected.unwrap_or(false)))
    }

    /// Pre-upload quota check on a single drive.
    ///
    /// Read-only `SELECT (used_bytes, quota_bytes) FROM storage.drives`;
    /// `QuotaExceeded` when `used_bytes + additional_bytes` would breach
    /// `quota_bytes` even counting current content only, version history
    /// left out ([`Self::eval_caps`]: history gives way after the write).
    /// A `NULL` `quota_bytes` short-circuits to `Ok(())` (unlimited drive
    /// — admin override / future system drives).
    ///
    /// Soft cap by design: the check/write window matches the
    /// user-quota path, bounded by the sweep interval. The clamp on
    /// `add_drive_storage_usage_delta` and the set-based reconciliation
    /// keep the counter honest; small over-quota slippage during the
    /// window is acceptable.
    pub async fn check_drive_quota(
        &self,
        drive_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let row: Option<(i64, Option<i64>)> =
            sqlx::query_as("SELECT used_bytes, quota_bytes FROM storage.drives WHERE id = $1")
                .bind(drive_id)
                .fetch_optional(self.pool.as_ref())
                .await
                .map_err(|e| {
                    DomainError::internal_error("StorageUsage", format!("drive quota lookup: {e}"))
                })?;

        let Some((used, quota)) = row else {
            // Anti-enum at the upload edge would normally map to 404,
            // but at this layer we surface the typed not-found and let
            // the caller decide how to react. In practice the upload
            // path resolves the drive id from a folder/file lookup
            // first, so this branch fires only on a deleted-drive race.
            return Err(DomainError::not_found("Drive", drive_id.to_string()));
        };
        self.eval_caps(None, Some((drive_id, used, quota)), additional_bytes)
            .await
    }

    /// The user-envelope and drive-cap verdicts, counting current content.
    ///
    /// Both counters include version history. When either would refuse
    /// `additional_bytes`, the gate asks whether the write fits beside the
    /// CURRENT content (`storage.file_versions_room`) and refuses only if
    /// it does not. The gate prunes nothing: once the write has landed,
    /// the usage-delta hooks prune the oldest versions
    /// ([`Self::settle_after_write`]), exactly as the tenant gate does.
    /// So a write refused by a later gate, or failing after this one,
    /// costs no history.
    ///
    /// Regression: phase A's rule, "a save is never refused because of
    /// history alone", held only after a save (the settle); every
    /// pre-write gate still counted history, so a write that fit the
    /// space current content leaves free was refused (507) while old
    /// versions filled it. Pinned in
    /// `tests/api/file_versions_quota_gates.hurl`, one write door each.
    ///
    /// The happy path costs nothing: the extra round trip runs only where
    /// the gate would otherwise refuse. Verdict precedence (envelope, then
    /// drive) and every refusal's shape are unchanged.
    async fn eval_caps(
        &self,
        user: Option<EnvelopeCols>,
        drive: Option<DriveCapCols>,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let verdict = match user {
            Some((_, used, quota)) => Self::eval_user_envelope(used, quota, additional_bytes),
            None => Ok(()),
        }
        .map_err(|e| ("user_quota", e))
        .and_then(|()| {
            match drive {
                Some((_, used, quota)) => Self::eval_drive_cap(used, quota, additional_bytes),
                None => Ok(()),
            }
            .map_err(|e| ("drive_quota", e))
        });
        let Err((reason, refusal)) = verdict else {
            return Ok(());
        };
        let drive_id = drive.map(|(id, _, _)| id);
        let user_id = user.map(|(id, _, _)| id);
        // Said here, for every door: the WebDAV and NextCloud ones have no
        // quota check of their own that could.
        let refuse = |refusal| {
            tracing::info!(
                target: "audit",
                event = "storage.quota_exceeded",
                reason,
                user_id = ?user_id,
                drive_id = ?drive_id,
                additional_bytes,
                "👮🏻‍♂️ write refused: it does not fit the storage quota",
            );
            Err(refusal)
        };
        // Beyond any quota a counter can hold: no history could make room.
        let Ok(additional) = i64::try_from(additional_bytes) else {
            return refuse(refusal);
        };
        let fits: bool = sqlx::query_scalar("SELECT storage.file_versions_room($1, $2, $3)")
            .bind(drive_id)
            .bind(user_id)
            .bind(additional)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("StorageUsage", format!("version room: {e}"))
            })?;
        if !fits {
            return refuse(refusal);
        }
        debug!(
            target: "oxicloud::versions",
            drive_id = ?drive_id,
            user_id = ?user_id,
            additional_bytes,
            "write admitted: it fits beside current content; history gives way after it",
        );
        Ok(())
    }

    /// After a write took `drive_id` over its cap, or its owner over their
    /// envelope: prune the oldest versions until both fit again
    /// (`storage.file_versions_settle` with no new bytes; the same pruning
    /// a save runs). The counterpart of [`Self::eval_caps`], which admits
    /// such a write without pruning. Best-effort, like the delta that
    /// called it: a failure is logged and left to the hourly
    /// `file_versions_retention` job, which prunes the same way.
    async fn settle_after_write(&self, drive_id: Uuid) {
        crate::infrastructure::repositories::pg::file_version_pg_repository::settle_versions(
            self.pool.as_ref(),
            drive_id,
            0,
        )
        .await;
    }

    /// Drive-cap verdict over already-fetched counters. Shared by
    /// [`Self::check_drive_quota`] and the fused
    /// [`Self::check_upload_quotas`] pair so both produce byte-identical
    /// errors.
    fn eval_drive_cap(
        used: i64,
        quota: Option<i64>,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let Some(quota) = quota else {
            return Ok(()); // unlimited
        };
        // Saturate on the i64 + u64 sum so a hostile / corrupt counter
        // can't silently overflow into a negative comparison.
        let projected = (used as i128) + (additional_bytes as i128);
        if projected > quota as i128 {
            return Err(DomainError::new(
                crate::common::errors::ErrorKind::QuotaExceeded,
                "Drive",
                format!(
                    "Drive quota exceeded: {} + {} > {} bytes",
                    used, additional_bytes, quota
                ),
            ));
        }
        Ok(())
    }

    /// User-envelope verdict over already-fetched counters. Shared by
    /// `check_storage_quota` and the fused [`Self::check_upload_quotas`]
    /// pair so both produce byte-identical errors.
    fn eval_user_envelope(used: i64, quota: i64, additional_bytes: u64) -> Result<(), DomainError> {
        // Quota of 0 means unlimited
        if quota <= 0 {
            return Ok(());
        }

        let additional = additional_bytes as i64;

        // Case 1: the single file alone exceeds the entire quota
        if additional > quota {
            let quota_fmt = format_bytes(quota);
            let file_fmt = format_bytes(additional);
            return Err(DomainError::quota_exceeded(format!(
                "File size ({}) exceeds your total storage quota ({})",
                file_fmt, quota_fmt
            )));
        }

        // Case 2: the upload would push usage over the quota
        if used + additional > quota {
            let available = (quota - used).max(0);
            let avail_fmt = format_bytes(available);
            let file_fmt = format_bytes(additional);
            return Err(DomainError::quota_exceeded(format!(
                "Not enough storage space. File size: {}, available: {}",
                file_fmt, avail_fmt
            )));
        }

        Ok(())
    }

    /// Tenant-quota verdict over already-fetched [`TenantCapCols`]. Shared
    /// by every gate so all produce the same error and the same audit
    /// line. Checked LAST, after the user envelope and the drive cap: a
    /// refusal names the narrowest limit that applies.
    ///
    /// The message carries no figures — the tenant's totals are the
    /// organisation's, not the uploading user's, to read.
    fn eval_tenant_cap(
        cols: TenantCapCols,
        additional_bytes: u64,
        user_id: Option<Uuid>,
        target_id: Uuid,
    ) -> Result<(), DomainError> {
        let (Some(tenant_id), Some(current), Some(quota)) = cols else {
            return Ok(()); // no quota on this tenant
        };
        let projected = (current.max(0) as i128) + (additional_bytes as i128);
        if projected <= quota as i128 {
            return Ok(());
        }
        tracing::info!(
            target: "audit",
            event = "tenancy.quota_exceeded",
            reason = "tenant_quota",
            tenant_id = %tenant_id,
            user_id = ?user_id,
            target_id = %target_id,
            current_bytes = current,
            additional_bytes,
            quota_bytes = quota,
            "👮🏻‍♂️ write refused: the tenant's storage quota is full",
        );
        Err(DomainError::new(
            crate::common::errors::ErrorKind::QuotaExceeded,
            "Tenant",
            "Your organization's storage quota is full",
        ))
    }

    /// Bytes the current tenant's quota still has room for, `None` without
    /// one. For the figures a client is SHOWN; the gates above read the
    /// same columns for themselves. Unreadable counts as no quota, like
    /// every other quota figure in a listing.
    ///
    /// Version history does not count against it (it gives way to new
    /// content), so neither does it here.
    pub async fn tenant_quota_room(&self) -> Option<i64> {
        if !tenant_context::is_multi_tenant() {
            return None;
        }
        let tenant = tenant_context::current()?;
        let (used, quota): (i64, i64) = sqlx::query_as(
            "SELECT tu.used_bytes - tu.version_bytes, t.storage_quota_bytes
               FROM storage.tenant_usage tu
               JOIN auth.tenants t ON t.id = tu.tenant_id
              WHERE tu.tenant_id = $1 AND t.storage_quota_bytes IS NOT NULL",
        )
        .bind(tenant.0)
        .fetch_optional(self.pool.as_ref())
        .await
        .inspect_err(|e| tracing::warn!("could not read the tenant's quota: {e}"))
        .ok()??;
        Some((quota - used.max(0)).max(0))
    }

    /// Fused pre-upload gate: user envelope + drive cap + tenant quota in
    /// ONE round-trip.
    ///
    /// Upload entry points used to run `check_storage_quota` then
    /// `check_drive_quota` as two serial point reads — and the NC chunked
    /// PUT pays that pair on EVERY chunk. One `LEFT JOIN` row carries both
    /// counter pairs; verdict precedence (user envelope first, then drive
    /// existence, then drive cap) and every error shape are identical to
    /// the two-call sequence (benches/ROUND12.md §6, 1.81x). The tenant
    /// quota (M2 phase B) rides on the same row and is checked last.
    /// Version history gives way at the envelope and the drive cap
    /// ([`Self::eval_caps`]); that round trip runs only where the gate
    /// would otherwise refuse.
    ///
    /// Row shape shared with [`Self::check_upload_quotas_by_folder`]:
    /// `(user_used, user_quota, drive_used, drive_quota, drive_id)` +
    /// [`TenantCapCols`].
    pub async fn check_upload_quotas(
        &self,
        user_id: Uuid,
        drive_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let row: Option<QuotaPairRow> = sqlx::query_as(concat!(
            "SELECT u.storage_used_bytes, u.storage_quota_bytes,
                    d.used_bytes, d.quota_bytes, d.id, ",
            tenant_cap_sql!(cols),
            " FROM auth.users u
              LEFT JOIN storage.drives d ON d.id = $2",
            tenant_cap_sql!(joins "u"),
            "WHERE u.id = $1"
        ))
        .bind(user_id)
        .bind(drive_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("upload quota lookup: {e}"))
        })?;

        let Some((uused, uquota, dused, dquota, found_drive, tid, tcur, tquota)) = row else {
            return Err(DomainError::not_found("User", user_id.to_string()));
        };
        let Some(found_drive) = found_drive else {
            // No drive, no write: the envelope verdict keeps its
            // precedence, and nothing is pruned for a write that cannot
            // happen.
            Self::eval_user_envelope(uused, uquota, additional_bytes)?;
            return Err(DomainError::not_found("Drive", drive_id.to_string()));
        };
        self.eval_caps(
            Some((user_id, uused, uquota)),
            Some((found_drive, dused.unwrap_or(0), dquota)),
            additional_bytes,
        )
        .await?;
        Self::eval_tenant_cap(
            (tid, tcur, tquota),
            additional_bytes,
            Some(user_id),
            drive_id,
        )
    }

    /// [`Self::check_upload_quotas`] with the drive resolved from a parent
    /// folder id — for the REST upload paths, which hold `folder_id`.
    /// A missing folder (or a folder whose drive vanished mid-race) maps to
    /// `not_found("Folder")`, exactly like `check_drive_quota_by_folder`.
    pub async fn check_upload_quotas_by_folder(
        &self,
        user_id: Uuid,
        folder_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        let row: Option<QuotaPairRow> = sqlx::query_as(concat!(
            "SELECT u.storage_used_bytes, u.storage_quota_bytes,
                    d.used_bytes, d.quota_bytes, d.id, ",
            tenant_cap_sql!(cols),
            " FROM auth.users u
              LEFT JOIN storage.folders f ON f.id = $2
              LEFT JOIN storage.drives d ON d.id = f.drive_id",
            tenant_cap_sql!(joins "u"),
            "WHERE u.id = $1"
        ))
        .bind(user_id)
        .bind(folder_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("upload quota lookup: {e}"))
        })?;

        let Some((uused, uquota, dused, dquota, found_drive, tid, tcur, tquota)) = row else {
            return Err(DomainError::not_found("User", user_id.to_string()));
        };
        let Some(found_drive) = found_drive else {
            // See `check_upload_quotas`: precedence kept, nothing pruned.
            Self::eval_user_envelope(uused, uquota, additional_bytes)?;
            return Err(DomainError::not_found("Folder", folder_id.to_string()));
        };
        self.eval_caps(
            Some((user_id, uused, uquota)),
            Some((found_drive, dused.unwrap_or(0), dquota)),
            additional_bytes,
        )
        .await?;
        Self::eval_tenant_cap(
            (tid, tcur, tquota),
            additional_bytes,
            Some(user_id),
            folder_id,
        )
    }

    /// Same as [`Self::check_drive_quota`] but resolves the drive id
    /// from a parent folder id. Mirrors
    /// [`Self::add_drive_storage_usage_delta_by_folder`] so the upload
    /// handler (which holds `folder_id` from the multipart form) can
    /// gate the write in one round trip. Returns
    /// `DomainError::not_found("Folder", …)` if the folder id doesn't
    /// resolve — the upload pipeline would 404 on that anyway.
    pub async fn check_drive_quota_by_folder(
        &self,
        folder_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        type Row = (
            Uuid,
            i64,
            Option<i64>,
            Option<Uuid>,
            Option<i64>,
            Option<i64>,
        );
        let row: Option<Row> = sqlx::query_as(concat!(
            "SELECT d.id, d.used_bytes, d.quota_bytes, ",
            tenant_cap_sql!(cols),
            " FROM storage.drives d
              JOIN storage.folders f ON f.drive_id = d.id",
            tenant_cap_sql!(joins "d"),
            "WHERE f.id = $1"
        ))
        .bind(folder_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("drive quota by folder: {e}"))
        })?;

        let Some((drive_id, used, quota, tid, tcur, tquota)) = row else {
            return Err(DomainError::not_found("Folder", folder_id.to_string()));
        };
        // `None` quota = unlimited drive; the tenant quota still applies.
        self.eval_caps(None, Some((drive_id, used, quota)), additional_bytes)
            .await?;
        Self::eval_tenant_cap((tid, tcur, tquota), additional_bytes, None, folder_id)
    }

    /// Interval helper — same clamping (min 30 s) the retired
    /// `start_reconciliation_job` applied, exposed so DI can pass a
    /// sanitised `Duration` to `JobRegistry::register`.
    pub fn reconciliation_interval(interval_secs: u64) -> std::time::Duration {
        std::time::Duration::from_secs(interval_secs.max(30))
    }
}

pub const USAGE_RECONCILE_JOB_NAME: &str = "usage_reconcile";

use crate::infrastructure::scheduler::{JobHandler, JobOutcome, JobRegistry, JobRunArgs, Mutates};
use async_trait::async_trait;

impl StorageUsageService {
    /// Register self with the periodic-job scheduler and return the
    /// same `Arc<Self>` for DI-style chaining. Scheduled tenant with
    /// interval = `max(30s, interval_secs)`. See
    /// `docs/plan/job-registry.md` Part 1.
    pub async fn register(
        self: Arc<Self>,
        registry: &JobRegistry,
        interval_secs: u64,
    ) -> Arc<Self> {
        let interval = Self::reconciliation_interval(interval_secs);
        registry.register(self.clone(), Some(interval), None).await;
        self
    }
}

#[async_trait]
impl JobHandler for StorageUsageService {
    fn name(&self) -> &str {
        USAGE_RECONCILE_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Recomputes the cached storage counters from the underlying file \
         sizes — drives first, then the per-user envelope derived from \
         them — and corrects any that drifted. This is the corrective \
         counterpart to drives_consistency, which only reports the drift."
    }

    /// Rewrites the counters it finds wrong. Safe to trigger: it recomputes
    /// from the files themselves, so a run is idempotent.
    fn mutates(&self) -> Mutates {
        Mutates::Always
    }

    /// Runs both reconciliation sweeps — drives first, then users —
    /// and reports the total number of rows corrected.
    ///
    /// **Sweep order matters.** The user envelope is computed from
    /// `SUM(drives.used_bytes)` over the caller's personal drives
    /// (`docs/plan/drive.md` §7). Running the user sweep before the
    /// drive sweep would read a stale per-drive counter and freeze
    /// the user counter on the previous tick's numbers — invisible in
    /// steady state, breaks any Hurl that trashes + sweeps within one
    /// call. See memory note `bug_storage_sweep_order_drive_first`.
    ///
    /// Failure of one sub-sweep short-circuits the tick to `Err`;
    /// operators see `outcome=err, cause=handler` in the scheduler
    /// log and the individual sweep's own `error!` line above it.
    ///
    /// `args.force` is ignored — reconciliation is idempotent and has
    /// no acceleration semantics; every run does the same set-based
    /// UPDATE regardless.
    async fn run(&self, _args: &JobRunArgs) -> JobOutcome {
        let drives = match self.update_all_drives_storage_usage().await {
            Ok(n) => n,
            Err(e) => return JobOutcome::err(format!("drive reconciliation failed: {e}")),
        };
        let users = match self.update_all_users_storage_usage().await {
            Ok(n) => n,
            Err(e) => return JobOutcome::err(format!("user reconciliation failed: {e}")),
        };
        // Tenant counters last: they are derived from the drive counters
        // the first sweep just corrected. The scheduler runs this job
        // once per tenant, in its scope; a tenant without a quota has no
        // counters and the call finds nothing to do.
        let tenant = match self.reconcile_tenant_usage().await {
            Ok(n) => n,
            Err(e) => return JobOutcome::err(format!("tenant reconciliation failed: {e}")),
        };
        JobOutcome::ok_with(
            drives + users + tenant,
            serde_json::json!({
                "drives_corrected": drives,
                "users_corrected": users,
                "tenant_corrected": tenant,
            }),
        )
    }
}

/**
 * Implementation of the StorageUsagePort trait to expose storage usage services
 * to the application layer.
 */
impl StorageUsagePort for StorageUsageService {
    async fn update_user_storage_usage(&self, user_id: Uuid) -> Result<i64, DomainError> {
        StorageUsageService::update_user_storage_usage(self, user_id).await
    }

    async fn update_user_storage_usage_by_username(
        &self,
        username: &str,
    ) -> Result<i64, DomainError> {
        StorageUsageService::update_user_storage_usage_by_username(self, username).await
    }

    /// Reconcile every internal user's cached usage in ONE set-based UPDATE.
    ///
    /// Replaces the previous shape (paginated user list + one spawned task
    /// per user, each issuing SUM + UPDATE — up to 2N queries and N
    /// concurrent tasks fighting for pool connections). A single GROUP BY
    /// over the covering index feeds all users at once, and the
    /// `IS DISTINCT FROM` guard skips rewriting rows whose value didn't
    /// change (no dead-tuple churn for idle users). This also removes the
    /// old `LIMIT 1000` page cap, which silently left users beyond the
    /// first thousand unreconciled.
    ///
    /// External users are excluded — they carry no storage by construction
    /// (DB CHECK `users_external_no_storage`).
    async fn update_all_users_storage_usage(&self) -> Result<u64, DomainError> {
        debug!("Starting storage-usage reconciliation sweep");

        // User envelope = SUM of `drives.used_bytes` across the user's
        // personal drives. Shared drives don't count against any user
        // (`docs/plan/drive.md` §7). The drive-side sweep runs FIRST
        // (`start_reconciliation_job`) so `drives.used_bytes` is
        // already honest by the time we read it here.
        //
        // Ownership lookup uses `role_grants` (canonical per §1) so
        // both the user's default personal AND any secondary
        // personals owned via Owner grants are summed. Secondaries
        // aren't user-creatable today, but a backfill or admin path
        // can produce them — covering that surface from day one.
        let result = sqlx::query(
            r#"
            UPDATE auth.users u
               SET storage_used_bytes = COALESCE(t.total, 0)
              FROM auth.users u2
              LEFT JOIN (
                    SELECT g.subject_id      AS user_id,
                           SUM(d.used_bytes)::bigint AS total
                      FROM storage.drives      d
                      JOIN storage.role_grants g
                        ON g.resource_type = 'drive'
                       AND g.resource_id   = d.id
                       AND g.role          = 'owner'
                       AND g.subject_type  = 'user'
                     WHERE d.kind = 'personal'
                     GROUP BY g.subject_id
                   ) t ON t.user_id = u2.id
             WHERE u.id = u2.id
               AND NOT u2.is_external
               AND u.storage_used_bytes IS DISTINCT FROM COALESCE(t.total, 0)
            "#,
        )
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            error!("Storage-usage reconciliation sweep failed: {}", e);
            DomainError::internal_error("StorageUsage", format!("reconciliation sweep: {e}"))
        })?;

        let corrected = result.rows_affected();
        info!(
            "Storage-usage reconciliation corrected {} user(s)",
            corrected
        );
        Ok(corrected)
    }

    async fn check_storage_quota(
        &self,
        user_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        // Narrow read — the full user row carries the up-to-512 KiB avatar
        // `image` column, paid on every upload quota check otherwise. The
        // tenant quota rides on the same row (M2 phase B): every door that
        // gates on the user envelope alone (WebDAV PUT, MOVE/COPY into a
        // personal drive) gets it without another round trip.
        type Row = (i64, i64, Option<Uuid>, Option<i64>, Option<i64>);
        let row: Option<Row> = sqlx::query_as(concat!(
            "SELECT u.storage_used_bytes, u.storage_quota_bytes, ",
            tenant_cap_sql!(cols),
            " FROM auth.users u",
            tenant_cap_sql!(joins "u"),
            "WHERE u.id = $1"
        ))
        .bind(user_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("StorageUsage", format!("user quota lookup: {e}"))
        })?;
        let Some((used, quota, tid, tcur, tquota)) = row else {
            return Err(DomainError::not_found("User", user_id.to_string()));
        };
        self.eval_caps(Some((user_id, used, quota)), None, additional_bytes)
            .await?;
        Self::eval_tenant_cap(
            (tid, tcur, tquota),
            additional_bytes,
            Some(user_id),
            user_id,
        )
    }

    async fn get_user_storage_info(&self, user_id: Uuid) -> Result<(i64, i64), DomainError> {
        // Narrow 2-column read (avatar-free) — runs on every folder PROPFIND
        // that reports quota. See benches/QUOTA-PATH.md.
        Ok(self.user_repository.get_storage_usage(user_id).await?)
    }

    async fn add_drive_storage_usage_delta(
        &self,
        drive_id: Uuid,
        delta: i64,
    ) -> Result<(), DomainError> {
        StorageUsageService::add_drive_storage_usage_delta(self, drive_id, delta).await
    }

    /// Reconcile every drive's cached `used_bytes` in ONE set-based UPDATE.
    ///
    /// Same shape as the per-user sweep above: `LEFT JOIN` over the
    /// `storage.files` aggregate keyed on `drive_id`, `IS DISTINCT
    /// FROM` guard to skip no-op rewrites so idle drives don't churn
    /// dead tuples. Runs from the same reconciliation ticker as the
    /// user sweep; failure is logged but doesn't stop the next tick.
    ///
    /// What a drive stores is `storage.drive_stored_bytes`: its files plus
    /// their versions (`docs/architecture/file-versions.md`). The same view
    /// feeds `drives_consistency`, so the two cannot disagree.
    ///
    /// Trashed files ARE included in the sum — matching the hot-path
    /// delta which never decrements on `move_to_trash`. Trash weight
    /// stays billed to the drive/user until permanent deletion (that's
    /// when the delta subtracts). Excluding trash here would make
    /// `used_bytes` oscillate between sweep runs and delta writes.
    async fn update_all_drives_storage_usage(&self) -> Result<u64, DomainError> {
        debug!("Starting drive storage-usage reconciliation sweep");
        let result = sqlx::query(
            r#"
            UPDATE storage.drives d
               SET used_bytes = COALESCE(t.total, 0)
              FROM storage.drives d2
              LEFT JOIN storage.drive_stored_bytes t ON t.drive_id = d2.id
             WHERE d.id = d2.id
               AND d.used_bytes IS DISTINCT FROM COALESCE(t.total, 0)
            "#,
        )
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            error!("Drive storage-usage reconciliation sweep failed: {}", e);
            DomainError::internal_error("StorageUsage", format!("drive reconciliation sweep: {e}"))
        })?;

        let corrected = result.rows_affected();
        info!(
            "Drive storage-usage reconciliation corrected {} drive(s)",
            corrected
        );
        // Unconditional invalidation — do NOT gate on
        // `rows_affected() > 0`. When a fire-and-forget delta has
        // already made SQL correct BEFORE the sweep runs, the sweep
        // touches zero rows but the cache may still hold the
        // pre-delta value from an earlier `GET /api/drives`. Gating
        // means the cache stays stale in exactly the case
        // `trigger-sweep` is called to fix. The invalidation cost is
        // small (moka `invalidate_all` on both caches); the
        // correctness guarantee matters. Regression avoidance:
        // drive_quota.hurl Step 6 exercises this race — 2nd upload's
        // delta lands during the 200 ms delay, sweep sees SQL is
        // already right → zero rows → without unconditional
        // invalidation, cache stays at the previous step's value.
        self.invalidate_drive_lookup_caches();
        Ok(corrected)
    }

    async fn check_drive_quota(
        &self,
        drive_id: Uuid,
        additional_bytes: u64,
    ) -> Result<(), DomainError> {
        StorageUsageService::check_drive_quota(self, drive_id, additional_bytes).await
    }
}

// Make StorageUsageService cloneable to support spawning concurrent tasks
impl Clone for StorageUsageService {
    fn clone(&self) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            user_repository: Arc::clone(&self.user_repository),
            drive_repo: self.drive_repo.clone(),
        }
    }
}

/// Format bytes into human-readable units for error messages.
fn format_bytes(bytes: i64) -> String {
    const KB: i64 = 1024;
    const MB: i64 = KB * 1024;
    const GB: i64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(feature = "integration_tests")]
// See the other `integration_tests` modules: with the feature on, the lib
// is also built as a plain dependency of `tests/`, where these helpers
// look unused.
#[allow(dead_code, unused_imports)]
mod version_room_integration_tests {
    //! The SQL behind the drive and user gates' verdict
    //! (`storage.file_versions_room`, see [`StorageUsageService::eval_caps`])
    //! and the pruning after a write (`storage.file_versions_settle` with
    //! no new bytes, [`StorageUsageService::settle_after_write`]), against
    //! a real database.
    //!
    //! Regression: phase A promised that a save is never refused because
    //! of version history alone, but kept that promise only after a save
    //! (the settle). The drive and user gates still compared counters
    //! that include history, so a write that fit beside the current
    //! content was refused (507) while old versions filled the quota.
    //! These pin the SQL half of the fix: the verdict counts current
    //! content and deletes nothing; once the write has landed, the OLDEST
    //! versions give way, just enough, never a file. The wire half, one
    //! write door each, is `tests/api/file_versions_quota_gates.hurl`.
    //!
    //! Everything runs in ONE transaction, for a tenant created inside it,
    //! and is rolled back: no fixture outlives the test.
    use super::*;
    use crate::integration_test_support::test_db_url;
    use sqlx::{Connection, PgConnection, Postgres, Transaction};

    type Tx<'a> = Transaction<'a, Postgres>;

    async fn tenant(tx: &mut Tx<'_>) {
        let tenant = Uuid::new_v4();
        sqlx::query("INSERT INTO auth.tenants (id, slug, display_name) VALUES ($1, $2, $2)")
            .bind(tenant)
            .bind(format!("vr-{}", &tenant.to_string()[..8]))
            .execute(&mut **tx)
            .await
            .unwrap();
        // Every row below defaults to this tenant, as in a request.
        sqlx::query("SELECT set_config('oxicloud.tenant_id', $1, true)")
            .bind(tenant.to_string())
            .execute(&mut **tx)
            .await
            .unwrap();
    }

    async fn user(tx: &mut Tx<'_>, name: &str, quota: i64) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role,
                                     storage_quota_bytes, storage_used_bytes, active, is_external)
             VALUES ($1, $1 || '@example.test', NULL, 'user'::auth.userrole,
                     $2, 0, TRUE, FALSE)
             RETURNING id",
        )
        .bind(name)
        .bind(quota)
        .fetch_one(&mut **tx)
        .await
        .unwrap()
    }

    /// A drive owned by `owner` (one owner grant), with its root folder
    /// and one 100-byte file charged to it, and to the owner's envelope
    /// when the drive is personal. Returns `(drive, file, blob hash)`.
    async fn drive(
        tx: &mut Tx<'_>,
        kind: &str,
        owner: Uuid,
        quota: Option<i64>,
    ) -> (Uuid, Uuid, String) {
        let drive: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.drives (kind, quota_bytes, used_bytes) VALUES ($1, $2, 100)
             RETURNING id",
        )
        .bind(kind)
        .bind(quota)
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        let root: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, drive_id, created_by) VALUES ('vr', $1, $2)
             RETURNING id",
        )
        .bind(drive)
        .bind(owner)
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        sqlx::query("UPDATE storage.drives SET root_folder_id = $2 WHERE id = $1")
            .bind(drive)
            .bind(root)
            .execute(&mut **tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO storage.role_grants
                 (subject_type, subject_id, resource_type, resource_id, role, granted_by)
             VALUES ('user', $1, 'drive', $2, 'owner', $1)",
        )
        .bind(owner)
        .bind(drive)
        .execute(&mut **tx)
        .await
        .unwrap();
        // One blob per drive, with references to spare for its versions.
        let hash = blake3::hash(drive.as_bytes()).to_hex().to_string();
        sqlx::query("INSERT INTO storage.blobs (hash, size, ref_count) VALUES ($1, 100, 10)")
            .bind(&hash)
            .execute(&mut **tx)
            .await
            .unwrap();
        let file: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.files (name, folder_id, blob_hash, size, drive_id)
             VALUES ('f.txt', $1, $2, 100, $3) RETURNING id",
        )
        .bind(root)
        .bind(&hash)
        .bind(drive)
        .fetch_one(&mut **tx)
        .await
        .unwrap();
        if kind == "personal" {
            charge_user(tx, owner, 100).await;
        }
        (drive, file, hash)
    }

    /// A version of `file`, superseded `hours_ago`, charged the way a save
    /// charges it: through the settle.
    async fn version(
        tx: &mut Tx<'_>,
        drive: Uuid,
        file: Uuid,
        hash: &str,
        size: i64,
        hours_ago: i32,
    ) {
        sqlx::query(
            "INSERT INTO storage.file_versions
                 (file_id, blob_hash, size, mime_type, content_modified_at, superseded_at)
             VALUES ($1, $2, $3, 'text/plain', now(), now() - make_interval(hours => $4))",
        )
        .bind(file)
        .bind(hash)
        .bind(size)
        .bind(hours_ago)
        .execute(&mut **tx)
        .await
        .unwrap();
        assert_eq!(settle(tx, drive, size).await, 0, "no cap is exceeded yet");
    }

    /// A write of `bytes` landing in `drive`, as the usage deltas apply
    /// it: the drive's counter, and its owner's when it is theirs.
    async fn land(tx: &mut Tx<'_>, drive: Uuid, owner: Option<Uuid>, bytes: i64) {
        sqlx::query("UPDATE storage.drives SET used_bytes = used_bytes + $2 WHERE id = $1")
            .bind(drive)
            .bind(bytes)
            .execute(&mut **tx)
            .await
            .unwrap();
        if let Some(owner) = owner {
            charge_user(tx, owner, bytes).await;
        }
    }

    async fn charge_user(tx: &mut Tx<'_>, user: Uuid, bytes: i64) {
        sqlx::query(
            "UPDATE auth.users SET storage_used_bytes = storage_used_bytes + $2 WHERE id = $1",
        )
        .bind(user)
        .bind(bytes)
        .execute(&mut **tx)
        .await
        .unwrap();
    }

    async fn settle(tx: &mut Tx<'_>, drive: Uuid, delta: i64) -> i64 {
        sqlx::query_scalar("SELECT storage.file_versions_settle($1, $2)")
            .bind(drive)
            .bind(delta)
            .fetch_one(&mut **tx)
            .await
            .unwrap()
    }

    async fn room(tx: &mut Tx<'_>, drive: Option<Uuid>, user: Option<Uuid>, bytes: i64) -> bool {
        sqlx::query_scalar("SELECT storage.file_versions_room($1, $2, $3)")
            .bind(drive)
            .bind(user)
            .bind(bytes)
            .fetch_one(&mut **tx)
            .await
            .unwrap()
    }

    async fn drive_used(tx: &mut Tx<'_>, drive: Uuid) -> i64 {
        sqlx::query_scalar("SELECT used_bytes FROM storage.drives WHERE id = $1")
            .bind(drive)
            .fetch_one(&mut **tx)
            .await
            .unwrap()
    }

    async fn user_used(tx: &mut Tx<'_>, user: Uuid) -> i64 {
        sqlx::query_scalar("SELECT storage_used_bytes FROM auth.users WHERE id = $1")
            .bind(user)
            .fetch_one(&mut **tx)
            .await
            .unwrap()
    }

    /// Sizes of the versions left in `drive`, oldest first.
    async fn history(tx: &mut Tx<'_>, drive: Uuid) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT v.size FROM storage.file_versions v
               JOIN storage.files f ON f.id = v.file_id
              WHERE f.drive_id = $1
              ORDER BY v.superseded_at",
        )
        .bind(drive)
        .fetch_all(&mut **tx)
        .await
        .unwrap()
    }

    async fn files_bytes(tx: &mut Tx<'_>, drive: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT COALESCE(SUM(size), 0)::bigint FROM storage.files WHERE drive_id = $1",
        )
        .bind(drive)
        .fetch_one(&mut **tx)
        .await
        .unwrap()
    }

    /// The drive cap (shared drives: a personal drive has no cap of its
    /// own, its owner's envelope is the cap).
    #[tokio::test]
    async fn the_drive_cap_counts_current_content_and_history_gives_way_after_the_write() {
        let mut conn = PgConnection::connect(&test_db_url())
            .await
            .expect("connect to integration-test PostgreSQL");
        let mut tx = conn.begin().await.unwrap();
        tenant(&mut tx).await;
        let owner = user(&mut tx, "vr-drive-owner", 0).await;
        let (drive, file, hash) = drive(&mut tx, "shared", owner, Some(300)).await;
        for (size, hours_ago) in [(50, 3), (60, 2), (70, 1)] {
            version(&mut tx, drive, file, &hash, size, hours_ago).await;
        }
        assert_eq!(drive_used(&mut tx, drive).await, 280);

        // 280 + 100 > 300, but 100 bytes of current content + 100 fit:
        // admitted, and the verdict deletes nothing.
        assert!(room(&mut tx, Some(drive), Some(owner), 100).await);
        assert_eq!(history(&mut tx, drive).await, vec![50, 60, 70]);
        // 100 + 201 > 300 even with no history at all: refused.
        assert!(!room(&mut tx, Some(drive), None, 201).await);
        assert_eq!(history(&mut tx, drive).await, vec![50, 60, 70]);

        // The write lands (380, 80 over): the two OLDEST versions give way
        // (50 + 60 ≥ 80), the newest stays, the file is untouched.
        land(&mut tx, drive, None, 100).await;
        assert_eq!(settle(&mut tx, drive, 0).await, 110);
        assert_eq!(history(&mut tx, drive).await, vec![70]);
        assert_eq!(drive_used(&mut tx, drive).await, 270);
        assert_eq!(files_bytes(&mut tx, drive).await, 100);
        // A shared drive is in no one's envelope.
        assert_eq!(user_used(&mut tx, owner).await, 0);
        // Within the cap again: nothing more goes.
        assert_eq!(settle(&mut tx, drive, 0).await, 0);

        // An unlimited drive always has room.
        sqlx::query("UPDATE storage.drives SET quota_bytes = NULL WHERE id = $1")
            .bind(drive)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(room(&mut tx, Some(drive), None, 1 << 40).await);

        tx.rollback().await.unwrap();
    }

    /// The user envelope spans every personal drive the user owns; their
    /// shared drives are not in it.
    #[tokio::test]
    async fn the_envelope_counts_current_content_across_the_users_personal_drives() {
        let mut conn = PgConnection::connect(&test_db_url())
            .await
            .expect("connect to integration-test PostgreSQL");
        let mut tx = conn.begin().await.unwrap();
        tenant(&mut tx).await;
        let u = user(&mut tx, "vr-envelope", 400).await;
        // Their own drive, and one handed over to them (owner departure).
        let (home, home_file, home_hash) = drive(&mut tx, "personal", u, None).await;
        let (extra, extra_file, extra_hash) = drive(&mut tx, "personal", u, None).await;
        // A shared drive they own, holding the oldest version of all.
        let (shared, shared_file, shared_hash) = drive(&mut tx, "shared", u, None).await;
        version(&mut tx, shared, shared_file, &shared_hash, 10, 4).await;
        version(&mut tx, home, home_file, &home_hash, 40, 3).await;
        version(&mut tx, extra, extra_file, &extra_hash, 50, 2).await;
        version(&mut tx, home, home_file, &home_hash, 60, 1).await;
        // Files 200 + personal history 150.
        assert_eq!(user_used(&mut tx, u).await, 350);

        // Current content 200: 200 bytes more fit, 201 do not. The shared
        // drive's 10 bytes of history are not the envelope's to give: were
        // they counted, 201 would fit.
        assert!(room(&mut tx, Some(home), Some(u), 200).await);
        assert!(!room(&mut tx, Some(home), Some(u), 201).await);
        // The user-only gate (no drive named) reads the same.
        assert!(room(&mut tx, None, Some(u), 200).await);
        assert!(!room(&mut tx, None, Some(u), 201).await);
        assert_eq!(user_used(&mut tx, u).await, 350);

        // A 100-byte write lands in home (450, 50 over): oldest first
        // across BOTH personal drives (40 in home, then 50 in extra); the
        // shared drive's older version is outside the envelope and stays.
        land(&mut tx, home, Some(u), 100).await;
        assert_eq!(settle(&mut tx, home, 0).await, 90);
        assert_eq!(history(&mut tx, home).await, vec![60]);
        assert_eq!(history(&mut tx, extra).await, Vec::<i64>::new());
        assert_eq!(history(&mut tx, shared).await, vec![10]);
        assert_eq!(drive_used(&mut tx, home).await, 260);
        assert_eq!(drive_used(&mut tx, extra).await, 100);
        assert_eq!(user_used(&mut tx, u).await, 360);
        assert_eq!(
            files_bytes(&mut tx, home).await + files_bytes(&mut tx, extra).await,
            200
        );

        // Unlimited (quota 0): always room.
        sqlx::query("UPDATE auth.users SET storage_quota_bytes = 0 WHERE id = $1")
            .bind(u)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(room(&mut tx, None, Some(u), 1 << 40).await);

        tx.rollback().await.unwrap();
    }
}
