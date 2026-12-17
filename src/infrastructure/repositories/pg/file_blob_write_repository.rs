//! PostgreSQL + Blob-backed file write repository.
//!
//! Implements `FileWritePort` using:
//! - `storage.files` table for metadata
//! - `DedupPort` for content-addressable blob storage on the filesystem
//!
//! File paths are resolved by querying the materialized `storage.folders.path`
//! column (O(1) per lookup), so no recursive CTEs are needed.

use moka::sync::Cache;
use sqlx::{PgConnection, PgPool};
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

use crate::application::dtos::display_helpers::category_order_for;
use crate::application::ports::file_version_ports::FileVersionPolicy;
use crate::application::ports::storage_ports::{CopyFolderTreeResult, FileWritePort};
use crate::common::errors::DomainError;
use crate::domain::entities::file::File;
use crate::domain::services::name_conflict::{ConflictPolicy, NameKind};
use crate::domain::services::path_service::{normalize_storage_name, normalize_storage_name_owned};
use crate::domain::services::placement::{Displaced, DisplacedFate, ParentChange, Relocation};

use super::displacement::{self, Placed};
use super::name_conflict_pg::{CandidateInsertError, elect_and_insert_in_tx};
use super::transaction_utils::retry_on_deadlock;
use crate::infrastructure::services::blob_handler::BlobHandler;

/// File write repository backed by PostgreSQL metadata + blob storage.
pub struct FileBlobWriteRepository {
    pool: Arc<PgPool>,
    dedup: Arc<BlobHandler>,
    /// Shared handle to `FileBlobReadRepository`'s file_id → blob_hash
    /// cache. Content swaps and hard deletes invalidate the mapping here
    /// so the read side can never serve a stale blob after a PUT update.
    hash_cache: Cache<String, String>,
    /// Whether a content swap keeps the replaced bytes as a version, and
    /// how many per file. Disabled by `new` (upstream behaviour: the old
    /// reference is released); production DI wires the configured policy
    /// through [`Self::with_version_policy`].
    versions: FileVersionPolicy,
}

/// Shared single-round-trip CTE that inserts into `storage.files` and
/// records the initial touch in `storage.file_content_touches`.
///
/// Bind parameters:
/// - `$1`: file name (`&str`)
/// - `$2`: parent folder id (`&str`, cast to `uuid`)
/// - `$3`: blob hash (`&str`)
/// - `$4`: size in bytes (`i64`)
/// - `$5`: mime type (`&str`)
/// - `$6`: `category_order` (`i16`)
/// - `$7`: caller id (`Uuid`)
/// - `$8`: optional client-asserted `content_modified_at` epoch seconds (`Option<f64>`)
const INSERT_FILE_CTE_SQL: &str = concat!(
    r#"
    WITH parent AS (
        SELECT id, drive_id, path FROM storage.folders WHERE id = $2::uuid
    ),
    new_file AS (
    INSERT INTO storage.files
        (name, folder_id, drive_id, blob_hash, size,
         mime_type, category_order, created_by, updated_by,
         content_modified_by,
         content_modified_at, media_sort_date)
    SELECT $1, parent.id, parent.drive_id, $3, $4,
           $5, $6, $7, $7,
           $7,
           COALESCE(to_timestamp($8), NOW()),
           -- Same value as content_modified_at, and it must be
           -- set HERE rather than left to the column default.
           --
           -- `media_sort_date` is COALESCE(captured_at,
           -- content_modified_at). At INSERT no `file_metadata`
           -- row can exist yet (its FK points at this row), so
           -- the chain reduces to `content_modified_at` — and
           -- the column's own DEFAULT is CURRENT_TIMESTAMP,
           -- which is a DIFFERENT value whenever the caller
           -- asserted an X-OC-Mtime. That left a fresh upload
           -- sorted by its arrival time while reporting a 2023
           -- mtime, caught by
           -- `photos_sort_date_content_clock.hurl`.
           --
           -- Deliberately not a BEFORE INSERT trigger: that
           -- would also fire for `copy_folder_tree`, which
           -- passes an explicit `media_sort_date` copied from
           -- the source so a copied photo keeps its place in
           -- the timeline. A trigger cannot tell an explicit
           -- value from a defaulted one and would clobber it.
           --
           -- A later EXIF extraction fires
           -- `trg_sync_media_sort_date` on the `file_metadata`
           -- insert, which recomputes the full COALESCE — so
           -- the `captured_at` arm still wins once it exists.
           COALESCE(to_timestamp($8), NOW())
      FROM parent
    RETURNING id, created_at, content_modified_at,
              created_by, updated_by
    ),
"#,
    // In the SAME statement as the row it describes: a content
    // change that commits without its touch is a change
    // `/api/files/recent-changes` can never recover, because there
    // is no second source to reconcile against.
    //
    // `touched_at` is `NOW()`, the moment the SERVER observed the
    // upload — NOT the row's `content_modified_at`, which is the
    // POSIX content clock and is client-assertable via
    // `X-OC-Mtime`. Every sync client and most photo uploads
    // assert one, so taking it here meant a holiday photo with a
    // 2019 mtime wrote a 2019 touch and never appeared in the feed
    // at all: outside a 90-day window the moment it was uploaded.
    // An event log needs event time. The `ON CONFLICT` cannot fire
    // for a brand-new file; it is here so every touch write in
    // this module reads identically.
    r#"
    touch AS (
        INSERT INTO storage.file_content_touches (file_id, user_id, touched_at)
        SELECT id, $7, NOW() FROM new_file
        ON CONFLICT (file_id, user_id)
            DO UPDATE SET touched_at = GREATEST(
                storage.file_content_touches.touched_at, EXCLUDED.touched_at)
    )
    SELECT id::text,
           (SELECT path FROM parent),
           EXTRACT(EPOCH FROM created_at)::bigint,
           EXTRACT(EPOCH FROM content_modified_at)::bigint,
           created_by,
           updated_by
      FROM new_file
    "#
);

impl FileBlobWriteRepository {
    pub fn new(
        pool: Arc<PgPool>,
        dedup: Arc<BlobHandler>,
        hash_cache: Cache<String, String>,
    ) -> Self {
        Self {
            pool,
            dedup,
            hash_cache,
            versions: FileVersionPolicy::disabled(),
        }
    }

    /// Keep replaced content as file versions (docs/architecture/file-versions.md).
    pub fn with_version_policy(mut self, policy: FileVersionPolicy) -> Self {
        self.versions = policy;
        self
    }

    /// Release an ingest's blob reference that the caller refused before
    /// reaching a write method (those release on their own failures).
    pub async fn release_uncommitted_blob(&self, blob_hash: &str) {
        self.dedup.release_uncommitted(blob_hash).await;
    }

    /// Take one MORE reference on a blob the caller already holds one on.
    ///
    /// Every write method here consumes the caller's reference and
    /// releases it when the write is refused. A caller with a fallback
    /// for a refusal (store as a conflicted copy, or as new content of
    /// the file that holds the name) needs the content to stay referenced
    /// across that refusal: it takes this second reference first and
    /// hands back whichever one it did not use with
    /// [`Self::release_uncommitted_blob`].
    pub async fn hold_extra_blob_reference(&self, blob_hash: &str) -> Result<(), DomainError> {
        self.dedup.add_reference(blob_hash).await
    }

    /// The live file that holds `name` in `folder_id`, if any. `name` is
    /// NFC-normalized like every stored name.
    pub async fn find_file_id_by_name(
        &self,
        folder_id: &str,
        name: &str,
    ) -> Result<Option<String>, DomainError> {
        let name = normalize_storage_name_owned(name.to_string());
        sqlx::query_scalar::<_, String>(
            "SELECT id::text FROM storage.files
              WHERE folder_id = $1::uuid AND name = $2 AND NOT is_trashed
              LIMIT 1",
        )
        .bind(folder_id)
        .bind(&name)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("FileBlobWrite", format!("name lookup: {e}")))
    }

    /// Creates a stub instance for testing — never hits PG.
    #[cfg(test)]
    pub fn new_stub() -> Self {
        use crate::infrastructure::services::blob_handler::BlobHandler;
        Self {
            pool: Arc::new(
                sqlx::pool::PoolOptions::<sqlx::Postgres>::new()
                    .max_connections(1)
                    .connect_lazy("postgres://invalid:5432/none")
                    .unwrap(),
            ),
            dedup: Arc::new(BlobHandler::new_stub()),
            hash_cache: Cache::builder().max_capacity(10_000).build(),
            versions: FileVersionPolicy::disabled(),
        }
    }

    /// Look up the materialized folder path. O(1) — no recursive CTE.
    ///
    /// Runs inside the transaction of the move or copy: after the commit, an
    /// error here would report a change as failed that has happened.
    async fn lookup_folder_path(
        conn: &mut PgConnection,
        folder_id: Option<Uuid>,
    ) -> Result<Option<String>, sqlx::Error> {
        match folder_id {
            Some(id) => {
                sqlx::query_scalar("SELECT path FROM storage.folders WHERE id = $1")
                    .bind(id)
                    .fetch_optional(conn)
                    .await
            }
            None => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn row_to_file(
        id: String,
        name: String,
        folder_id: Option<String>,
        folder_path: Option<String>,
        size: i64,
        mime_type: String,
        created_at: i64,
        modified_at: i64,
        blob_hash: String,
        created_by: Option<Uuid>,
        updated_by: Option<Uuid>,
    ) -> Result<File, DomainError> {
        File::from_materialized_row(
            id,
            name,
            folder_path.as_deref(),
            size as u64,
            mime_type,
            folder_id,
            created_at as u64,
            modified_at as u64,
            blob_hash,
            created_by,
            updated_by,
        )
        .map_err(|e| DomainError::internal_error("FileBlobWrite", format!("entity: {e}")))
    }

    /// Refreshes `category_order` after a rename. It follows the NAME, not
    /// just the MIME: renaming `notes` to `notes.ini` changes the category
    /// (Text -> Config) while the MIME stays `text/plain`. The column is what
    /// the search type filter MATCHES on — not `mime_type` — so a stale value
    /// leaves the file sorting and filtering under its previous type,
    /// silently, until something else rewrites it.
    ///
    /// A statement of its own, because the new value needs
    /// `category_order_for` and that mapping lives in Rust: re-encoding it in
    /// SQL is what `20260527000001_files_category_order.sql` warns against.
    /// `IS DISTINCT FROM` means the common rename — one that does not change
    /// the extension class — writes nothing at all. `updated_at` is
    /// deliberately NOT touched: the rename already bumped it, and a second
    /// bump would move the ETag twice for one user action.
    async fn refresh_category_order(&self, file_id: Uuid, name: &str, mime_type: &str) {
        if let Err(e) = sqlx::query(
            "UPDATE storage.files
                SET category_order = $2
              WHERE id = $1 AND category_order IS DISTINCT FROM $2",
        )
        .bind(file_id)
        .bind(category_order_for(name, mime_type))
        .execute(self.pool.as_ref())
        .await
        {
            // Best-effort: the rename has committed and is what the caller
            // asked for. A stale category is a wrong search bucket, not
            // lost data, and `content_rescan` recomputes it — so this is
            // logged rather than failing the rename and leaving the user
            // unable to rename a file at all.
            tracing::warn!(
                target: "oxicloud::files",
                error = %e,
                file_id = %file_id,
                "rename committed but category_order was not refreshed; the \
                 file may sort and filter under its previous type until \
                 content_rescan runs"
            );
        }
    }

    /// Drops the read-side file_id → blob_hash mapping of a replaced file
    /// whose row is gone.
    fn forget_deleted(&self, displaced: Option<&Displaced>) {
        if let Some(item) = displaced
            && item.kind == NameKind::File
            && item.fate == DisplacedFate::Delete
        {
            self.hash_cache.invalidate(&item.id.to_string());
        }
    }

    /// Derive `drive_id` from the parent folder. Post-D7: only the
    /// drive is needed — the legacy `user_id` column is no longer
    /// written on new rows.
    async fn resolve_parent_drive(&self, folder_id: Option<&str>) -> Result<Uuid, DomainError> {
        match folder_id {
            Some(fid) => sqlx::query_scalar::<_, Uuid>(
                "SELECT drive_id FROM storage.folders WHERE id = $1::uuid",
            )
            .bind(fid)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("FileBlobWrite", format!("parent lookup: {e}"))
            })?
            .ok_or_else(|| DomainError::not_found("Folder", fid)),
            // Same reasoning as the owner lookup below: caller error, not
            // server error.
            None => Err(DomainError::validation_error(
                "folder_id is required: the destination folder determines the \
                 target drive",
            )),
        }
    }

    /// Atomically swap the blob hash of a file.
    ///
    /// Uses a CTE to capture the old hash before updating so the old blob
    /// reference can be decremented afterwards. Compensates on failure by
    /// removing the new blob reference.
    ///
    /// `modified_at`: if `Some`, sets **`content_modified_at` only** to that
    /// Unix timestamp; if `None`, that column gets `NOW()`. Either way
    /// `updated_at` gets `NOW()` — a client-asserted value never reaches it.
    /// Returns `(new_hash, content_modified_at_epoch)` on success, so callers
    /// can rebuild the fresh entity without re-reading the row.
    ///
    /// Both columns move here because this is a **content** mutation: the
    /// bytes changed, so POSIX mtime changed, and any row touch changes ctime.
    /// They move to *different values* though — see the comment on the SET
    /// clause. The two also diverge on the paths that do not come through here
    /// — rename, move, trash, grant, favourite — which bump `updated_at`
    /// alone. That split is the whole point of `content_modified_at`; see
    /// `docs/plan/normalize-file-dates.md` §1 and
    /// `docs/architecture/dates.md`. Callers must have validated a
    /// client-asserted `modified_at` against the trust bounds first (reject
    /// more than an hour ahead, reject before 2000-01-01, 400 and never clamp).
    ///
    /// §14: `updated_by = $5` (caller_id). The caller mutated this
    /// row — not the row's owner. D2 shared drives let non-owners
    /// overwrite content; the previous `updated_by = f.user_id` would
    /// have silently recorded the wrong principal.
    /// `expected_hash`, when `Some`, turns this into a real
    /// compare-and-swap: the SET clause only takes effect if the row's
    /// `blob_hash` still matches at the moment the `FOR UPDATE` lock is
    /// held (same statement, same transaction — no gap a concurrent
    /// writer can land in). A mismatch leaves the row untouched and is
    /// reported back via the `matched` flag rather than silently
    /// overwriting a sibling PATCH's content. `None` preserves the old
    /// blind-overwrite behaviour for PUT/WOPI/chunked-upload finalize,
    /// where last-write-wins is the intended HTTP semantics.
    async fn swap_blob_hash(
        &self,
        file_id: &str,
        new_hash: &str,
        new_size: i64,
        modified_at: Option<i64>,
        caller_id: Uuid,
        expected_hash: Option<&str>,
    ) -> Result<(String, i64), DomainError> {
        // Atomic CTE: capture old hash then conditionally update in one
        // round-trip, no TOCTOU. The CASE arms make the SET a no-op when
        // `expected_hash` is given and doesn't match `old.blob_hash` —
        // the row is still returned (with its unchanged values) so the
        // caller can tell "mismatch" apart from "file not found".
        // Deadlock victims (40P01) retry before the compensation below runs —
        // a successful retry must keep the new blob reference alive.
        //
        // The two clocks below are set from DIFFERENT expressions on purpose,
        // and aligning them is a regression, not a tidy-up:
        //
        //   content_modified_at  ← COALESCE(to_timestamp($4), NOW())
        //   updated_at           ← NOW(), always
        //
        // `$4` is the client-asserted `X-OC-Mtime`. It belongs in the content
        // clock, which is what it describes. It must NOT reach `updated_at`:
        // ctime is the one timestamp a client cannot influence, and that is
        // precisely what makes it usable for audit, consistency sweeps and
        // retention. POSIX draws the same line — `utimensat` sets atime and
        // mtime, never ctime.
        //
        // Both arms keep the `expected_hash` CAS guard, so a failed
        // compare-and-swap still writes neither.
        //
        // The statement is assembled with `concat!` so the two additions below
        // can carry their reasoning inline without putting `--` comments in
        // the SQL itself; it is still one `&'static str` at compile time, as
        // in `pg_job_store::RUN_SUMMARY_SELECT_LIST`.
        let (old_hash, content_modified_at, matched, drive_id, versioned, version_delta) =
            match retry_on_deadlock("files.swap_blob_hash", || {
                sqlx::query_as::<_, (String, i64, bool, Uuid, bool, i64)>(concat!(
                    r#"
                WITH old AS (
                    SELECT id, tenant_id, drive_id, blob_hash, size, mime_type,
                           content_modified_at, content_modified_by
                      FROM storage.files WHERE id = $3::uuid FOR UPDATE
                ),
                upd AS (
                UPDATE storage.files f
                   SET blob_hash = CASE WHEN $6::text IS NULL OR old.blob_hash = $6
                                        THEN $1 ELSE f.blob_hash END,
                       size = CASE WHEN $6::text IS NULL OR old.blob_hash = $6
                                   THEN $2 ELSE f.size END,
                       updated_at = CASE WHEN $6::text IS NULL OR old.blob_hash = $6
                                         THEN NOW() ELSE f.updated_at END,
                       content_modified_at = CASE WHEN $6::text IS NULL OR old.blob_hash = $6
                                         THEN COALESCE(to_timestamp($4), NOW()) ELSE f.content_modified_at END,
                       updated_by = CASE WHEN $6::text IS NULL OR old.blob_hash = $6
                                         THEN $5 ELSE f.updated_by END,
"#,
                    // The principal half of the content clock, moving with it
                    // under the same guard. `updated_by` above cannot stand in:
                    // it also moves on rename and move, so it would credit a
                    // renamer for this caller's bytes.
                    r#"
                       content_modified_by = CASE WHEN $6::text IS NULL OR old.blob_hash = $6
                                         THEN $5 ELSE f.content_modified_by END
                  FROM old
                 WHERE f.id = old.id
                RETURNING f.id AS file_id,
                          old.blob_hash AS old_hash,
                          f.content_modified_at,
                          ($6::text IS NULL OR old.blob_hash = $6) AS matched
                ),
"#,
                    // `WHERE matched` is what makes a failed compare-and-swap
                    // write NONE of the three — clock, principal, touch.
                    // Without it a losing racer would still claim the file in
                    // its lane on `/api/files/recent-changes` while having
                    // changed nothing.
                    //
                    // `touched_at` is `NOW()` — the moment the SERVER observed
                    // this person change the file — and deliberately NOT the
                    // row's `content_modified_at`. The two answer different
                    // questions, and conflating them broke the feature on its
                    // first real upload: `content_modified_at` is the POSIX
                    // content clock and is client-assertable via `X-OC-Mtime`,
                    // so a photo carrying a 2019 mtime landed a 2019 touch and
                    // was invisible in a 90-day window the instant it arrived.
                    // An event log needs event time: monotonic, server-owned,
                    // and never spoofable by a sync client.
                    //
                    // `GREATEST` on conflict so a replay or a node with a
                    // trailing clock can never move a lane backwards.
                    r#"
                touch AS (
                    INSERT INTO storage.file_content_touches (file_id, user_id, touched_at)
                    SELECT file_id, $5, NOW() FROM upd WHERE matched
                    ON CONFLICT (file_id, user_id)
                        DO UPDATE SET touched_at = GREATEST(
                            storage.file_content_touches.touched_at, EXCLUDED.touched_at)
                ),
"#,
                    // File versions (docs/architecture/file-versions.md).
                    //
                    // The replaced bytes become a version row IN THIS
                    // STATEMENT, and that row takes over the reference the
                    // file row held on them — nothing is released and
                    // re-taken, so there is no instant at which the old
                    // content is unreferenced and reapable. Same guard as
                    // the touch (`matched`): a lost compare-and-swap keeps
                    // no version. Same-content rewrites keep none either:
                    // the bytes did not change, so there is nothing to
                    // restore, and the surplus reference is released below
                    // exactly as before.
                    //
                    // The values come from `old`, which every sub-statement
                    // reads from the same pre-UPDATE snapshot — i.e. the
                    // content clock and principal of the bytes as they were
                    // while current.
                    r#"
                ver AS (
                    INSERT INTO storage.file_versions
                        (tenant_id, file_id, blob_hash, size, mime_type,
                         content_modified_at, content_modified_by, superseded_by)
                    SELECT old.tenant_id, old.id, old.blob_hash, old.size, old.mime_type,
                           old.content_modified_at, old.content_modified_by, $5
                      FROM old JOIN upd ON upd.file_id = old.id
                     WHERE $7 AND upd.matched AND old.blob_hash <> $1
                    RETURNING size
                ),
"#,
                    // Per-file cap: keep the newest `$8 - 1` existing
                    // versions plus the one inserted above. The subquery
                    // reads the snapshot (the new row is not in it), which
                    // is what makes `OFFSET $8 - 1` the right cut. The
                    // per-row trigger on `file_versions` releases each
                    // pruned version's blob reference.
                    r#"
                pruned AS (
                    DELETE FROM storage.file_versions v
                     WHERE $8 > 0
                       AND EXISTS (SELECT 1 FROM ver)
                       AND v.id IN (SELECT pv.id FROM storage.file_versions pv
                                     WHERE pv.file_id = $3::uuid
                                     ORDER BY pv.superseded_at DESC, pv.id DESC
                                     OFFSET GREATEST($8 - 1, 0))
                    RETURNING v.size
                )
                SELECT upd.old_hash,
                       EXTRACT(EPOCH FROM upd.content_modified_at)::bigint,
                       upd.matched,
                       (SELECT drive_id FROM old),
                       EXISTS (SELECT 1 FROM ver),
                       (COALESCE((SELECT SUM(size) FROM ver), 0)
                        - COALESCE((SELECT SUM(size) FROM pruned), 0))::bigint
                  FROM upd
                "#
                ))
                .bind(new_hash)
                .bind(new_size)
                .bind(file_id)
                .bind(modified_at.map(|t| t as f64))
                .bind(caller_id)
                .bind(expected_hash)
                .bind(self.versions.enabled)
                .bind(self.versions.max_per_file as i32)
                .fetch_optional(self.pool.as_ref())
            })
            .await
            {
                Ok(Some(row)) => row,
                Ok(None) => {
                    // File not found — compensate: remove the new blob ref
                    if let Err(e) = self.dedup.remove_reference(new_hash).await {
                        tracing::error!("Blob orphaned after missing file: {}", e);
                    }
                    return Err(DomainError::not_found("File", file_id));
                }
                Err(e) => {
                    // UPDATE failed — compensate: remove the new blob ref
                    if let Err(rollback_err) = self.dedup.remove_reference(new_hash).await {
                        tracing::error!(
                            "Blob orphaned after failed UPDATE — hash: {}, err: {}",
                            &new_hash[..12],
                            rollback_err
                        );
                    }
                    return Err(DomainError::internal_error(
                        "FileBlobWrite",
                        format!("update: {e}"),
                    ));
                }
            };

        if !matched {
            // CAS lost the race — some other writer's content is now the
            // row's truth. Release the blob we ingested for nothing;
            // nothing was written.
            if let Err(e) = self.dedup.remove_reference(new_hash).await {
                tracing::error!("Blob orphaned after CAS mismatch: {}", e);
            }
            return Err(DomainError::precondition_failed(
                "File",
                "content was modified concurrently",
            ));
        }

        // Release exactly one reference — whether or not the hash changed.
        //
        // The caller handed us one reference on `new_hash`
        // (`update_file_content_with_blob`: "swap_blob_hash consumes its
        // reference"), and the row holds exactly one afterwards. When the
        // content changed, the one to drop is the row's old hash. When it did
        // not, `old_hash == new_hash`, and the one to drop is the caller's
        // surplus — the same value either way, so one unconditional release is
        // correct in both cases.
        //
        // Guarding this on `old_hash != new_hash` leaked one reference per
        // same-content rewrite, which is what `manifest_refcount_mismatch`
        // reported: a document saved repeatedly over identical bytes accrued
        // references it could never shed, so its blob could never reach
        // `ref_count = 0` and never be reclaimed. The guard reads as an
        // optimisation — skip a decrement that would be followed by an
        // increment — and is only wrong because the increment already happened
        // in the caller. Best-effort by design: a failure here over-counts
        // (a storage leak), which `blobs_consistency` detects and repairs,
        // whereas failing the request would discard a write that succeeded.
        //
        // Unless a version took it: then the row's old reference now
        // belongs to `storage.file_versions`, and releasing it here would
        // leave the version naming content nothing pins — the next GC
        // would reap restorable history.
        if versioned {
            self.settle_version_bytes(drive_id, version_delta).await;
        } else if let Err(e) = self.dedup.remove_reference(&old_hash).await {
            tracing::warn!(
                "Failed to decrement old blob ref {}: {}",
                &old_hash[..12],
                e
            );
        }

        Ok((new_hash.to_string(), content_modified_at))
    }

    /// Charge `delta` bytes of version history to `drive_id` (and its
    /// personal owner), then prune the oldest versions if a cap is now
    /// exceeded — [`super::file_version_pg_repository::settle_versions`].
    /// Best-effort like every other usage delta: the counters are a cache
    /// the `usage_reconcile` sweep recomputes, so a failure here is a
    /// bounded drift, never a failed write.
    async fn settle_version_bytes(&self, drive_id: Uuid, delta: i64) {
        super::file_version_pg_repository::settle_versions(self.pool.as_ref(), drive_id, delta)
            .await;
        // A kept version adds bytes to the tenant too; if that took it
        // over its storage quota (M2 phase B), its oldest versions go.
        // A separate statement, after the settle committed, so the settle
        // never holds the tenant row while pruning reaches other drives.
        if delta > 0 {
            super::tenant_quota_pg_repository::prune_tenant_of_drive(self.pool.as_ref(), drive_id)
                .await;
        }
    }

    /// Register a file row pointing at a blob already stored in the chunk
    /// store (the upload-ingest layer streamed the content in). Consumes the
    /// caller's blob reference: any failure releases it before returning.
    ///
    /// §14: `created_by = $7 = updated_by = caller_id` — authorship
    /// belongs to the principal performing the upload, not to the parent
    /// folder's owner. In D2 shared drives a non-owner member can upload
    /// into a folder Alice owns; binding `parent.user_id` would have
    /// silently recorded Alice as the author.
    // Flat column values for one INSERT — see the trait declarations.
    #[allow(clippy::too_many_arguments)]
    async fn save_file_with_blob_impl(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob_hash: &str,
        size: u64,
        caller_id: Uuid,
        content_modified_at: Option<i64>,
    ) -> Result<File, DomainError> {
        // NFC-normalize at the last touch before the DB bind. Same
        // reasoning as `folder_db_repository::create_folder`: every write
        // surface that lands here — REST multipart upload, by-hash instant
        // upload, chunked-upload complete, WOPI create-fallback, WebDAV
        // PUT, NC PUT, NC chunked-upload assemble — passes raw client
        // bytes. macOS Finder emits NFD; canonicalising once here closes
        // every audited entry-point at one choke-point. `is_nfc_quick`
        // fast path is one table-lookup for the ~99% of names already NFC.
        let name = normalize_storage_name_owned(name);

        // Root files have no parent folder to derive an owner from — keep the
        // previous resolve_user_id(None) contract (release the ref, error out).
        let Some(fid) = folder_id.as_deref() else {
            if let Err(rollback_err) = self.dedup.remove_reference(blob_hash).await {
                tracing::error!(
                    "Blob orphaned after missing folder_id — hash: {}, err: {}",
                    &blob_hash[..12],
                    rollback_err
                );
            }
            // A missing required field is the caller's error, not the
            // server's. As `internal_error` this surfaced as 500 /
            // `error_type: Internal Error`, which the SPA cannot tell apart
            // from the server breaking — so a malformed upload looked like an
            // outage. The OpenAPI body description called the field optional,
            // which is how it came to be omitted in the first place.
            return Err(DomainError::validation_error(
                "folder_id is required: the destination folder determines the \
                 file's owner and drive",
            ));
        };

        // ONE round-trip: derive owner + materialized path from the parent
        // folder and insert in a single statement. (Was resolve_user_id +
        // INSERT + lookup_folder_path = 3 trips, two of them re-reading the
        // same folders row.) An empty `parent` CTE — the folder vanished
        // between ingest and insert — inserts zero rows, which surfaces as a
        // clean NotFound instead of a generic owner-resolution error.
        //
        // Deadlock victims (40P01) retry before the compensation below runs —
        // a successful retry must keep the blob reference alive. The final
        // attempt's error falls through untouched so the 23505 mapping holds
        // (a retried INSERT can legitimately lose to a concurrent identical
        // upload).
        // Post-D7: `user_id` omitted from the INSERT column list and the
        // parent CTE. `drive_id` alone is the inherit-from-parent axis;
        // provenance is `created_by` / `updated_by` (§14).
        //
        // `content_modified_by` takes the same `$7` as those two: the uploader
        // authored these bytes, so they are the content principal as well as
        // the creator. The values diverge the moment anyone else overwrites the
        // file, which is the whole reason the column exists separately.
        //
        // The `touch` arm records the same thing in
        // `storage.file_content_touches`, in the SAME statement and stamped
        // with the server's `NOW()` rather than the file's content clock —
        // see the comment on that arm for why the two must not be conflated.
        let result = retry_on_deadlock("files.insert", || {
            sqlx::query_as::<_, (String, String, i64, i64, Option<Uuid>, Option<Uuid>)>(
                INSERT_FILE_CTE_SQL,
            )
            .bind(&name)
            .bind(fid)
            .bind(blob_hash)
            .bind(size as i64)
            .bind(&content_type)
            .bind(category_order_for(&name, &content_type))
            .bind(caller_id)
            // `to_timestamp` takes double precision; NULL falls through the
            // COALESCE to NOW(), which is the no-header case.
            .bind(content_modified_at.map(|s| s as f64))
            .fetch_optional(self.pool.as_ref())
        })
        .await;

        let (id, folder_path, created_at, updated_at, created_by, updated_by) = match result {
            Ok(Some(row)) => row,
            Ok(None) => {
                if let Err(rollback_err) = self.dedup.remove_reference(blob_hash).await {
                    tracing::error!(
                        "Blob orphaned after missing parent folder — hash: {}, err: {}",
                        &blob_hash[..12],
                        rollback_err
                    );
                }
                return Err(DomainError::not_found("Folder", fid));
            }
            Err(e) => {
                if let Err(rollback_err) = self.dedup.remove_reference(blob_hash).await {
                    tracing::error!(
                        "Blob orphaned after failed INSERT — hash: {}, err: {}",
                        &blob_hash[..12],
                        rollback_err
                    );
                }
                if let sqlx::Error::Database(ref db_err) = e
                    && db_err.code().as_deref() == Some("23505")
                {
                    // Idempotent re-upload: if the conflicting file already
                    // holds IDENTICAL content (same folder, same name, same
                    // blob hash), treat this as success and return that file
                    // instead of erroring. Re-uploading a partially-uploaded
                    // folder then becomes a clean no-op for everything that
                    // already landed — only the genuinely missing files
                    // transfer — instead of surfacing hundreds of spurious
                    // "already exists" failures. The duplicate blob reference
                    // taken during ingest was just released above, so the
                    // existing file's own reference is the only one (correct);
                    // a different-content clash still returns the conflict.
                    match self.fetch_identical_file(fid, &name, blob_hash).await {
                        Ok(Some(existing)) => {
                            tracing::info!(
                                "♻️ IDEMPOTENT UPLOAD: {} already present, identical content (hash: {})",
                                name,
                                &blob_hash[..12]
                            );
                            return Ok(existing);
                        }
                        Ok(None) => {} // genuine conflict (different content)
                        Err(lookup_err) => {
                            tracing::warn!(
                                "idempotency lookup failed for {} (hash {}): {} — returning conflict",
                                name,
                                &blob_hash[..12],
                                lookup_err
                            );
                        }
                    }
                    return Err(DomainError::already_exists(
                        "File",
                        format!("'{name}' already exists in this folder"),
                    ));
                }
                return Err(DomainError::internal_error(
                    "FileBlobWrite",
                    format!("insert: {e}"),
                ));
            }
        };

        tracing::info!(
            "📡 STREAMING WRITE: {} ({} bytes, hash: {})",
            name,
            size,
            &blob_hash[..12]
        );

        Self::row_to_file(
            id,
            name,
            folder_id,
            Some(folder_path),
            size as i64,
            content_type,
            created_at,
            updated_at,
            blob_hash.to_string(),
            created_by,
            updated_by,
        )
    }

    /// Variant of [`Self::save_file_with_blob_impl`] that atomically elects the
    /// first free disambiguated sibling name (`stem (2).ext`, `stem (3).ext`, …)
    /// when `on_conflict == ConflictPolicy::Rename`.
    ///
    /// Consumes the caller's blob reference: released ONLY if every candidate
    /// fails definitively, never between `SAVEPOINT` retries.
    #[allow(clippy::too_many_arguments)]
    async fn save_file_with_blob_rename_impl(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob_hash: &str,
        size: u64,
        caller_id: Uuid,
        content_modified_at: Option<i64>,
    ) -> Result<File, DomainError> {
        let name = normalize_storage_name_owned(name);

        let Some(fid) = folder_id.as_deref() else {
            if let Err(rollback_err) = self.dedup.remove_reference(blob_hash).await {
                tracing::error!(
                    "Blob orphaned after missing folder_id — hash: {}, err: {}",
                    &blob_hash[..12],
                    rollback_err
                );
            }
            return Err(DomainError::validation_error(
                "folder_id is required: the destination folder determines the \
                 file's owner and drive",
            ));
        };

        let Ok(fid_uuid) = Uuid::parse_str(fid) else {
            if let Err(rollback_err) = self.dedup.remove_reference(blob_hash).await {
                tracing::error!(
                    "Blob orphaned after invalid folder_id — hash: {}, err: {}",
                    &blob_hash[..12],
                    rollback_err
                );
            }
            return Err(DomainError::not_found("Folder", fid));
        };

        let elected = elect_and_insert_in_tx(
            self.pool.as_ref(),
            "files.insert_on_conflict",
            "File",
            fid_uuid,
            &name,
            NameKind::File,
            |conn, candidate| {
                let fid_str = fid.to_string();
                let blob_hash_owned = blob_hash.to_string();
                let content_type_owned = content_type.clone();
                Box::pin(async move {
                    let cat_order = category_order_for(&candidate, &content_type_owned);
                    let row = sqlx::query_as::<
                        _,
                        (String, String, i64, i64, Option<Uuid>, Option<Uuid>),
                    >(INSERT_FILE_CTE_SQL)
                    .bind(&candidate)
                    .bind(&fid_str)
                    .bind(&blob_hash_owned)
                    .bind(size as i64)
                    .bind(&content_type_owned)
                    .bind(cat_order)
                    .bind(caller_id)
                    .bind(content_modified_at.map(|s| s as f64))
                    .fetch_optional(conn)
                    .await?;

                    match row {
                        Some((id, folder_path, created_at, updated_at, created_by, updated_by)) => {
                            Ok((
                                id,
                                candidate,
                                folder_path,
                                created_at,
                                updated_at,
                                created_by,
                                updated_by,
                            ))
                        }
                        None => Err(CandidateInsertError::ParentNotFound),
                    }
                })
            },
        )
        .await;

        let (id, actual_name, folder_path, created_at, updated_at, created_by, updated_by) =
            match elected {
                Ok(row) => row,
                Err(err) => {
                    if let Err(rollback_err) = self.dedup.remove_reference(blob_hash).await {
                        tracing::error!(
                            "Blob orphaned after failed rename-on-conflict INSERT — hash: {}, err: {}",
                            &blob_hash[..12],
                            rollback_err
                        );
                    }
                    return Err(err);
                }
            };

        tracing::info!(
            "📡 STREAMING WRITE (rename on conflict): {} ({} bytes, hash: {})",
            actual_name,
            size,
            &blob_hash[..12]
        );

        Self::row_to_file(
            id,
            actual_name,
            folder_id,
            Some(folder_path),
            size as i64,
            content_type,
            created_at,
            updated_at,
            blob_hash.to_string(),
            created_by,
            updated_by,
        )
    }

    /// Fetch a non-trashed file in `folder_id` named `name` whose content blob
    /// is `blob_hash` — the "is this re-upload byte-identical?" probe that makes
    /// uploads idempotent on a name conflict. `Ok(None)` means the conflicting
    /// file has *different* content (a genuine clash the caller must report).
    async fn fetch_identical_file(
        &self,
        folder_id: &str,
        name: &str,
        blob_hash: &str,
    ) -> Result<Option<File>, DomainError> {
        // Post-D7: `f.user_id` is nullable on new rows; use
        // `Option<Uuid>` to accept NULL.
        let row = sqlx::query_as::<
            _,
            (
                String,
                String,
                i64,
                i64,
                Option<Uuid>,
                Option<Uuid>,
                i64,
                String,
            ),
        >(
            r#"
            SELECT f.id::text, fo.path,
                   EXTRACT(EPOCH FROM f.created_at)::bigint,
                   EXTRACT(EPOCH FROM f.content_modified_at)::bigint,
                   f.created_by, f.updated_by, f.size, f.mime_type
              FROM storage.files f
              JOIN storage.folders fo ON fo.id = f.folder_id
             WHERE f.folder_id = $1::uuid
               AND f.name = $2
               AND f.blob_hash = $3
               AND NOT f.is_trashed
             LIMIT 1
            "#,
        )
        .bind(folder_id)
        .bind(name)
        .bind(blob_hash)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| {
            DomainError::internal_error("FileBlobWrite", format!("idempotency lookup: {e}"))
        })?;

        let Some((
            id,
            folder_path,
            created_at,
            updated_at,
            created_by,
            updated_by,
            size,
            mime_type,
        )) = row
        else {
            return Ok(None);
        };

        Self::row_to_file(
            id,
            name.to_string(),
            Some(folder_id.to_string()),
            Some(folder_path),
            size,
            mime_type,
            created_at,
            updated_at,
            blob_hash.to_string(),
            created_by,
            updated_by,
        )
        .map(Some)
    }
}

impl FileWritePort for FileBlobWriteRepository {
    async fn save_file_with_blob(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob_hash: &str,
        size: u64,
        caller_id: Uuid,
        content_modified_at: Option<i64>,
    ) -> Result<File, DomainError> {
        self.save_file_with_blob_impl(
            name,
            folder_id,
            content_type,
            blob_hash,
            size,
            caller_id,
            content_modified_at,
        )
        .await
    }

    async fn save_file_with_blob_on_conflict(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        blob_hash: &str,
        size: u64,
        caller_id: Uuid,
        content_modified_at: Option<i64>,
        on_conflict: ConflictPolicy,
    ) -> Result<File, DomainError> {
        match on_conflict {
            // `Replace` needs an authorization decision on the file that
            // holds the name, which is the service's to take
            // (`FileUploadService::save_new_file_resolving`). Here it is
            // the plain insert, and the collision is reported as it is.
            ConflictPolicy::Fail | ConflictPolicy::Replace => {
                self.save_file_with_blob_impl(
                    name,
                    folder_id,
                    content_type,
                    blob_hash,
                    size,
                    caller_id,
                    content_modified_at,
                )
                .await
            }
            ConflictPolicy::Rename => {
                self.save_file_with_blob_rename_impl(
                    name,
                    folder_id,
                    content_type,
                    blob_hash,
                    size,
                    caller_id,
                    content_modified_at,
                )
                .await
            }
        }
    }

    async fn relocate_file(
        &self,
        file_id: &str,
        to: &Relocation,
        displaced: Option<&Displaced>,
        caller_id: Uuid,
    ) -> Result<File, DomainError> {
        // NFC-normalize the client-supplied name at the last touch — same
        // reasoning as `save_file_with_blob_impl`. REST rename and every DAV
        // MOVE funnel here.
        let new_name = to.name.as_deref().map(normalize_storage_name);
        let (changes_parent, new_parent) = match &to.parent {
            ParentChange::Keep => (false, None),
            ParentChange::To(None) => (true, None),
            ParentChange::To(Some(parent_id)) => (
                true,
                Some(
                    Uuid::parse_str(parent_id)
                        .map_err(|_| DomainError::not_found("Folder", parent_id.as_str()))?,
                ),
            ),
        };

        // Parent and name change in ONE statement, after `displaced` left
        // its spot in the same transaction. They used to be three separate
        // commits (delete the target, move, rename): moving `x.txt` onto
        // `b/y.txt` failed half-way whenever `b` had an `x.txt` of its own,
        // and `y.txt` was already gone for good.
        //
        // §14: `updated_by = $3` (caller_id) — the caller mutated this row.
        // The destination folder's owner has no claim to authorship of it
        // (Alice moves Bob's file into Charlie's drive — `updated_by` must
        // be Alice).
        let (row, folder_path) = retry_on_deadlock("files.relocate", || async {
            let mut tx = self.pool.begin().await?;
            let mut new_drive_id = None;
            if let Some(parent_id) = new_parent {
                new_drive_id = displacement::lock_parent(&mut tx, parent_id).await?;
                if new_drive_id.is_none() {
                    return Ok(Placed::ParentGone(parent_id.to_string()));
                }
            }
            if let Some(item) = displaced
                && !displacement::set_aside(&mut tx, item, caller_id).await?
            {
                return Ok(Placed::SpotChanged);
            }
            let row = sqlx::query_as::<
                _,
                (
                    Uuid,
                    String,
                    Option<Uuid>,
                    i64,
                    String,
                    i64,
                    i64,
                    Option<Uuid>,
                    Option<Uuid>,
                ),
            >(
                r#"
                UPDATE storage.files
                   SET folder_id  = CASE WHEN $4 THEN $1 ELSE folder_id END,
                       drive_id   = COALESCE($5, drive_id),
                       name       = COALESCE($6, name),
                       updated_at = NOW(),
                       updated_by = $3
                 WHERE id = $2::uuid AND NOT is_trashed
                RETURNING id, name, folder_id, size, mime_type,
                          EXTRACT(EPOCH FROM created_at)::bigint,
                          -- NOT `updated_at`, even though this statement just
                          -- bumped it. This slot is the entity's `modified_at`,
                          -- which is the CONTENT clock — and a move or rename
                          -- does not change the bytes. Returning the fresh
                          -- `updated_at` would hand the caller a moved mtime
                          -- and a moved ETag for untouched content: the
                          -- precise regression §2 exists to kill.
                          EXTRACT(EPOCH FROM content_modified_at)::bigint,
                          created_by, updated_by
                "#,
            )
            .bind(new_parent)
            .bind(file_id)
            .bind(caller_id)
            .bind(changes_parent)
            .bind(new_drive_id)
            .bind(&new_name)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(row) = row else {
                return Ok(Placed::SourceGone);
            };
            if let Some(item) = displaced
                && !item.sits_at(row.2, &row.1)
            {
                return Ok(Placed::SpotChanged);
            }
            let folder_path = Self::lookup_folder_path(&mut tx, row.2).await?;
            tx.commit().await?;
            Ok(Placed::Done((row, folder_path)))
        })
        .await
        .map_err(|e| {
            // A taken name is the caller's problem (409 + `AlreadyExists`,
            // which the SPA keys its friendly copy off), not an internal
            // error.
            if displacement::is_name_taken(&e) {
                return DomainError::already_exists(
                    "File",
                    match &new_name {
                        Some(name) => format!("'{name}' already exists"),
                        None => {
                            "destination already contains a file with the same name".to_string()
                        }
                    },
                );
            }
            DomainError::internal_error("FileBlobWrite", format!("relocate: {e}"))
        })?
        .into_result("File", file_id)?;
        self.forget_deleted(displaced);

        if new_name.is_some() {
            self.refresh_category_order(row.0, &row.1, &row.4).await;
        }

        Self::row_to_file(
            row.0.to_string(),
            row.1,
            row.2.map(|id| id.to_string()),
            folder_path,
            row.3,
            row.4,
            row.5,
            row.6,
            String::new(),
            row.7,
            row.8,
        )
    }

    async fn copy_file(
        &self,
        file_id: &str,
        target_folder_id: Option<String>,
        new_name: Option<&str>,
        displaced: Option<&Displaced>,
        caller_id: Uuid,
    ) -> Result<File, DomainError> {
        // Two statements in one transaction: insert the new row (same
        // blob_hash — blob content is never copied, dedup makes this
        // zero-copy), then run the shared satellite fan-out.
        //
        // `storage.copy_file_satellites` is the single home for everything
        // that follows a file on copy — dead properties and the
        // manifest-aware blob reference — shared with
        // `storage.copy_folder_tree`. Two sites implementing that
        // separately is what let the tree path ship a version that missed
        // manifests entirely (migration `20261019000000`).
        //
        // It cannot be a CTE arm: data-modifying CTEs all observe the same
        // snapshot, so a function called alongside the INSERT would not see
        // the new `storage.files` row it needs to read `blob_hash` from,
        // and the dead-property INSERT would fail its foreign key. Hence a
        // real transaction — which also fixes the reference being
        // best-effort before: a failed `add_reference` used to log a
        // warning and leave a copy holding no reference at all, the exact
        // shape that gets its content reaped.
        //
        // §14: `created_by = $4 = updated_by = caller_id` — the caller
        // authored this copy. The previous binding used
        // `dest_folder.user_id` which silently recorded the destination
        // folder's owner as the author when Adam copied a file into
        // Alice's folder.
        let target = target_folder_id
            .as_deref()
            .map(|id| Uuid::parse_str(id).map_err(|_| DomainError::not_found("Folder", id)))
            .transpose()?;
        // NFC-normalize the destination name at the last touch before the
        // bind. `new_name = None` means "keep the source's stored name" —
        // that path is already normalized (either by an earlier write here
        // or, for pre-fix rows, deliberately left as-is per operator
        // decision to not touch historical NFD content). Only fresh
        // client-supplied `new_name` needs the pass; WebDAV `COPY` with a
        // Destination header renaming a file is the canonical caller.
        let rename_to = new_name.map(normalize_storage_name);

        // Content provenance is NOT set here. `storage.copy_file_satellites`
        // below preserves `content_modified_at` / `content_modified_by` from
        // the source and duplicates its content-touch lanes — the same place
        // that already carries dead properties, the blob reference and
        // file-keyed attachments, and for the same reason it gives there:
        // copying bytes does not make the copier their author.
        //
        // Both copy paths call that function, which is what keeps the
        // single-file and folder-tree copies from drifting; projecting the
        // columns in this INSERT would have left `copy_folder_tree` to
        // remember separately.
        let (row, folder_path) = retry_on_deadlock("files.copy", || async {
            let mut tx = self.pool.begin().await?;
            // Without a target the copy stays next to its source.
            let parent_id = match target {
                Some(id) => Some(id),
                None => {
                    sqlx::query_scalar::<_, Option<Uuid>>(
                        "SELECT folder_id FROM storage.files
                          WHERE id = $1::uuid AND NOT is_trashed",
                    )
                    .bind(file_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .flatten()
                }
            };
            let Some(parent_id) = parent_id else {
                return Ok(Placed::SourceGone);
            };
            // The destination may be in another drive than the source; the
            // copy belongs to the DESTINATION's.
            let Some(drive_id) = displacement::lock_parent(&mut tx, parent_id).await? else {
                return Ok(Placed::ParentGone(parent_id.to_string()));
            };
            if let Some(item) = displaced
                && !displacement::set_aside(&mut tx, item, caller_id).await?
            {
                return Ok(Placed::SpotChanged);
            }

            let row = sqlx::query_as::<
                _,
                (
                    String,
                    String,
                    Option<Uuid>,
                    i64,
                    String,
                    i64,
                    i64,
                    String,
                    Option<Uuid>,
                    Option<Uuid>,
                ),
            >(
                r#"
                WITH src AS (
                    SELECT name, blob_hash, size, mime_type, category_order
                      FROM storage.files
                     WHERE id = $1::uuid AND NOT is_trashed
                ),
                new_file AS (
                    INSERT INTO storage.files
                        (name, folder_id, drive_id, blob_hash, size,
                         mime_type, category_order, created_by, updated_by)
                    SELECT COALESCE($3::text, src.name),
                           $2,
                           $5,
                           src.blob_hash,
                           src.size,
                           src.mime_type,
                           src.category_order,
                           $4,
                           $4
                      FROM src
                    RETURNING id,
                              id::text AS id_text,
                              name, folder_id, size, mime_type,
                              EXTRACT(EPOCH FROM created_at)::bigint AS created_at,
                              EXTRACT(EPOCH FROM content_modified_at)::bigint AS content_modified_at,
                              blob_hash,
                              created_by,
                              updated_by
                )
                SELECT id_text, name, folder_id, size, mime_type,
                       created_at, content_modified_at,
                       blob_hash, created_by, updated_by
                  FROM new_file
                "#,
            )
            .bind(file_id)
            .bind(parent_id)
            .bind(&rename_to)
            .bind(caller_id)
            .bind(drive_id)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(row) = row else {
                return Ok(Placed::SourceGone);
            };
            if let Some(item) = displaced
                && !item.sits_at(row.2, &row.1)
            {
                return Ok(Placed::SpotChanged);
            }
            // `row.0` is the new file's id as text; PG casts it.
            sqlx::query("SELECT storage.copy_file_satellites(ARRAY[$1::uuid], ARRAY[$2::uuid])")
                .bind(file_id)
                .bind(&row.0)
                .execute(&mut *tx)
                .await?;

            let folder_path = Self::lookup_folder_path(&mut tx, row.2).await?;
            tx.commit().await?;
            Ok(Placed::Done((row, folder_path)))
        })
        .await
        .map_err(|e| {
            if displacement::is_name_taken(&e) {
                return DomainError::already_exists(
                    "File",
                    "a file with this name already exists in the target folder",
                );
            }
            DomainError::internal_error("FileBlobWrite", format!("copy: {e}"))
        })?
        .into_result("File", file_id)?;
        self.forget_deleted(displaced);

        let blob_hash = &row.7;

        // No `add_reference` here: `copy_file_satellites` took it inside the
        // transaction above, so a copy that exists always holds a reference.

        tracing::info!(
            "📋 BLOB COPY: {} (hash: {}, zero-copy via dedup)",
            row.1,
            &blob_hash[..12]
        );

        Self::row_to_file(
            row.0,
            row.1,
            row.2.map(|id| id.to_string()),
            folder_path,
            row.3,
            row.4,
            row.5,
            row.6,
            row.7,
            row.8,
            row.9,
        )
    }

    async fn delete_file(&self, id: &str) -> Result<(), DomainError> {
        let file_id = Uuid::parse_str(id).map_err(|_| DomainError::not_found("File", id))?;
        let deleted = async {
            let mut conn = self.pool.acquire().await?;
            displacement::delete_file(&mut conn, file_id).await
        }
        .await
        .map_err(|e| DomainError::internal_error("FileBlobWrite", format!("delete: {e}")))?;

        if !deleted {
            return Err(DomainError::not_found("File", id));
        }

        // Drop the read-side file_id → blob_hash mapping for the dead row.
        self.hash_cache.invalidate(id);
        Ok(())
    }

    async fn update_file_content_with_blob(
        &self,
        file_id: &str,
        blob_hash: &str,
        size: u64,
        modified_at: Option<i64>,
        caller_id: Uuid,
        expected_hash: Option<&str>,
    ) -> Result<(String, i64), DomainError> {
        // The content was already ingested into the chunk store by the
        // upload-ingest layer; swap_blob_hash consumes its reference and
        // releases it on failure.
        let swapped = self
            .swap_blob_hash(
                file_id,
                blob_hash,
                size as i64,
                modified_at,
                caller_id,
                expected_hash,
            )
            .await?;
        // The file now maps to a different blob — drop the read-side cache
        // entry so streaming downloads cannot serve the previous content
        // for the rest of its TTI window.
        self.hash_cache.invalidate(file_id);
        Ok(swapped)
    }

    async fn register_file_deferred(
        &self,
        name: String,
        folder_id: Option<String>,
        content_type: String,
        size: u64,
        caller_id: Uuid,
    ) -> Result<(File, PathBuf), DomainError> {
        // NFC-normalize at the last touch before the DB bind — same
        // reasoning as `save_file_with_blob_impl`. Deferred registration
        // is the write-behind cache's fast-path (row up first, blob
        // hash filled in on the async callback); it takes fresh client
        // input via chunked-upload finalize among others, so NFD is
        // reachable here too.
        let name = normalize_storage_name_owned(name);

        // For deferred registration we use a placeholder hash.
        // The write-behind cache will call update_file_content later.
        let placeholder_hash = "0000000000000000000000000000000000000000000000000000000000000000";

        // Post-D7: `user_id` omitted from the INSERT column list.
        // §14: `created_by = <caller> = updated_by`.
        //
        // With a parent folder this is the SAME single-round-trip `WITH
        // parent AS (…) INSERT … RETURNING` template `persist_file` uses:
        // the old shape ran three queries per uploaded file — parent drive
        // SELECT, INSERT, parent path SELECT — with the first and third
        // re-reading the identical folders row (benches/ROUND11.md
        // §Q1: 3 → 1 round-trips on the default REST upload path).
        let (row, folder_path) = if let Some(fid) = folder_id.as_deref() {
            let row = retry_on_deadlock("files.insert_deferred", || {
                sqlx::query_as::<_, (String, String, i64, i64, Option<Uuid>, Option<Uuid>)>(
                    r#"
                    WITH parent AS (
                        SELECT id, drive_id, path FROM storage.folders WHERE id = $2::uuid
                    )
                    INSERT INTO storage.files
                        (name, folder_id, drive_id, blob_hash, size,
                         mime_type, category_order, created_by, updated_by)
                    SELECT $1, parent.id, parent.drive_id, $3, $4, $5, $6, $7, $7
                      FROM parent
                    RETURNING id::text,
                              (SELECT path FROM parent),
                              EXTRACT(EPOCH FROM created_at)::bigint,
                              EXTRACT(EPOCH FROM content_modified_at)::bigint,
                              created_by,
                              updated_by
                    "#,
                )
                .bind(&name)
                .bind(fid)
                .bind(placeholder_hash)
                .bind(size as i64)
                .bind(&content_type)
                .bind(category_order_for(&name, &content_type))
                .bind(caller_id)
                .fetch_optional(self.pool.as_ref())
            })
            .await
            .map_err(|e| DomainError::internal_error("FileBlobWrite", format!("deferred: {e}")))?
            // 0 rows ⇒ the parent folder doesn't exist — same not-found the
            // old `resolve_parent_drive` first query produced.
            .ok_or_else(|| DomainError::not_found("Folder", fid))?;
            ((row.0, row.2, row.3, row.4, row.5), Some(row.1))
        } else {
            let drive_id = self.resolve_parent_drive(None).await?;
            let row = retry_on_deadlock("files.insert_deferred", || {
                sqlx::query_as::<_, (String, i64, i64, Option<Uuid>, Option<Uuid>)>(
                    r#"
                    INSERT INTO storage.files
                        (name, folder_id, drive_id, blob_hash, size,
                         mime_type, category_order, created_by, updated_by)
                    VALUES ($1, NULL, $2, $3, $4, $5, $6, $7, $7)
                    RETURNING id::text,
                              EXTRACT(EPOCH FROM created_at)::bigint,
                              EXTRACT(EPOCH FROM content_modified_at)::bigint,
                              created_by,
                              updated_by
                    "#,
                )
                .bind(&name)
                .bind(drive_id)
                .bind(placeholder_hash)
                .bind(size as i64)
                .bind(&content_type)
                .bind(category_order_for(&name, &content_type))
                .bind(caller_id)
                .fetch_one(self.pool.as_ref())
            })
            .await
            .map_err(|e| DomainError::internal_error("FileBlobWrite", format!("deferred: {e}")))?;
            (row, None)
        };

        let file = Self::row_to_file(
            row.0.clone(),
            name,
            folder_id,
            folder_path,
            size as i64,
            content_type,
            row.1,
            row.2,
            String::new(),
            row.3,
            row.4,
        )?;

        // The target_path is not meaningful for blob storage (content goes to .blobs/)
        // but the WriteBehindCache API requires it. We return a synthetic path.
        let target_path = PathBuf::from(format!(".pending/{}", row.0));

        Ok((file, target_path))
    }

    // ── Trash operations ──

    async fn move_to_trash(&self, file_id: &str, caller_id: Uuid) -> Result<(), DomainError> {
        let id = Uuid::parse_str(file_id).map_err(|_| DomainError::not_found("File", file_id))?;
        let trashed = async {
            let mut conn = self.pool.acquire().await?;
            displacement::trash_file(&mut conn, id, caller_id).await
        }
        .await
        .map_err(|e| DomainError::internal_error("FileBlobWrite", format!("trash: {e}")))?;

        if !trashed {
            return Err(DomainError::not_found("File", file_id));
        }
        Ok(())
    }

    async fn restore_from_trash(
        &self,
        file_id: &str,
        _original_path: &str,
        caller_id: Uuid,
    ) -> Result<(), DomainError> {
        // §14: `updated_by = $2` (caller_id), see move_file.
        let result = sqlx::query(
            r#"
            UPDATE storage.files
               SET is_trashed = FALSE,
                   trashed_at = NULL,
                   folder_id = COALESCE(original_folder_id, folder_id),
                   original_folder_id = NULL,
                   updated_at = NOW(),
                   updated_by = $2
             WHERE id = $1::uuid AND is_trashed
            "#,
        )
        .bind(file_id)
        .bind(caller_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| {
            // 23505 → AlreadyExists. Restore sets `is_trashed = FALSE`
            // and `folder_id = COALESCE(original_folder_id, folder_id)`;
            // if the user created a new file with the same name at the
            // original location while this one was in trash, the
            // UPDATE collides on the files (folder_id, name) unique
            // constraint. Mirrors `rename_file`'s and `move_file`'s
            // 23505 translation.
            if let sqlx::Error::Database(ref db_err) = e
                && db_err.code().as_deref() == Some("23505")
            {
                return DomainError::already_exists(
                    "File",
                    "the original location already contains a file with the same name".to_string(),
                );
            }
            DomainError::internal_error("FileBlobWrite", format!("restore: {e}"))
        })?;

        if result.rows_affected() == 0 {
            return Err(DomainError::not_found("File", file_id));
        }
        Ok(())
    }

    async fn delete_file_permanently(&self, file_id: &str) -> Result<(), DomainError> {
        // Read blob_hash before deletion so we can clean up disk after the
        // PG trigger has decremented the ref_count.
        let blob_hash: Option<String> =
            sqlx::query_scalar("SELECT blob_hash FROM storage.files WHERE id = $1::uuid")
                .bind(file_id)
                .fetch_optional(self.pool.as_ref())
                .await
                .map_err(|e| {
                    DomainError::internal_error("FileBlobWrite", format!("fetch blob_hash: {e}"))
                })?;

        // DELETE fires `trg_files_decrement_blob_ref` — post-2026-08-23
        // it dispatches manifest-first (see migration
        // `20261017000000_file_delete_trigger_manifest_aware.sql`):
        // decrements `chunk_manifests.ref_count` if the hash names a
        // manifest (walking chunks on last-ref), else falls back to
        // `storage.blobs.ref_count`. Counter state after this call is
        // already correct.
        self.delete_file(file_id).await?;

        // Physical cleanup only. `cleanup_if_orphaned` was previously
        // manifest-aware and did counter compensation for the old
        // trigger's over-decrement; after the trigger rewrite it's a
        // legacy-blob-eager-reap helper — safe to keep calling
        // unconditionally (no-op for CDC hashes; reaps legacy blobs
        // that reached ref_count = 0).
        if let Some(hash) = blob_hash {
            self.dedup.cleanup_if_orphaned(&hash).await;
        }

        Ok(())
    }

    async fn copy_folder_tree(
        &self,
        source_folder_id: &str,
        target_parent_id: Option<String>,
        dest_name: Option<String>,
        displaced: Option<&Displaced>,
        caller_id: Uuid,
    ) -> Result<CopyFolderTreeResult, DomainError> {
        // NFC-normalize the caller-supplied rename before handing off to
        // the PG stored function. `dest_name = None` keeps the source's
        // stored name (already normalized on ingest for post-fix rows;
        // pre-fix historical NFD deliberately preserved). Only WebDAV
        // COPY-a-folder-tree-with-rename passes a fresh client string.
        let dest_name = dest_name.map(normalize_storage_name_owned);
        let target = target_parent_id
            .as_deref()
            .map(|id| Uuid::parse_str(id).map_err(|_| DomainError::not_found("Folder", id)))
            .transpose()?;

        let row = retry_on_deadlock("folders.copy_tree", || async {
            let mut tx = self.pool.begin().await?;
            if let Some(parent_id) = target
                && displacement::lock_parent(&mut tx, parent_id)
                    .await?
                    .is_none()
            {
                return Ok(Placed::ParentGone(parent_id.to_string()));
            }
            if let Some(item) = displaced
                && !displacement::set_aside(&mut tx, item, caller_id).await?
            {
                return Ok(Placed::SpotChanged);
            }
            let row = sqlx::query_as::<_, (String, i64, i64)>(
                "SELECT new_root_id, folders_copied, files_copied \
                   FROM storage.copy_folder_tree($1::uuid, $2, $3)",
            )
            .bind(source_folder_id)
            .bind(target)
            .bind(&dest_name)
            .fetch_one(&mut *tx)
            .await?;
            if let Some(item) = displaced {
                let (parent_id, name) = sqlx::query_as::<_, (Option<Uuid>, String)>(
                    "SELECT parent_id, name FROM storage.folders WHERE id = $1::uuid",
                )
                .bind(&row.0)
                .fetch_one(&mut *tx)
                .await?;
                if !item.sits_at(parent_id, &name) {
                    return Ok(Placed::SpotChanged);
                }
            }
            tx.commit().await?;
            Ok(Placed::Done(row))
        })
        .await
        .map_err(|e| {
            // Map PG P0002 (no_data_found) to NotFound
            if let sqlx::Error::Database(ref db_err) = e
                && db_err.code().as_deref() == Some("P0002")
            {
                return DomainError::not_found("Folder", source_folder_id);
            }
            if displacement::is_name_taken(&e) {
                return DomainError::already_exists(
                    "Folder",
                    "a folder with this name already exists in the target location",
                );
            }
            DomainError::internal_error("FileBlobWrite", format!("copy_folder_tree: {e}"))
        })?
        .into_result("Folder", source_folder_id)?;
        self.forget_deleted(displaced);

        tracing::info!(
            "📂 TREE COPY: {} folders + {} files (root: {}, zero-copy via dedup)",
            row.1,
            row.2,
            &row.0[..8]
        );

        Ok(CopyFolderTreeResult {
            new_root_folder_id: row.0,
            folders_copied: row.1,
            files_copied: row.2,
        })
    }
}

// Content provenance: `content_modified_by` and `storage.file_content_touches`
// (`docs/plan/recently-modified.md` §1b, §2). These run against a real
// database because the invariants live in the SQL — the CAS guard on the touch
// arm, and the `ON CONFLICT` that collapses repeated saves — and none of that
// is observable from a unit test.
//
// Fixtures are prefixed `rust-test-prov-<test>-` — one scope PER TEST, for the
// reason spelled out on `test_pool` — and deleted by that scope BEFORE the test
// seeds, not only after: cleanup at the end does not run when an assertion
// fails, and a leaked row would then fail every later run for an unrelated
// reason. Every assertion filters on this test's own ids — never on a count
// over the whole table, which other suites are writing to concurrently.
#[cfg(all(test, feature = "integration_tests"))]
mod content_provenance_tests {
    use super::*;
    use crate::integration_test_support::{ensure_clean_test_db, seeded_drive, test_db_url};
    use chrono::{DateTime, Duration, Utc};
    use sqlx::postgres::PgPoolOptions;

    const PREFIX: &str = "rust-test-prov-";
    /// Arbitrary but well-formed: `storage.files.blob_hash` has no FK, so a
    /// fixture needs no blob on disk.
    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// A pool plus the caller's OWN fixture prefix, `rust-test-prov-<tag>-`.
    ///
    /// The per-test scope is load-bearing, not tidiness. `cargo test
    /// --workspace --tests` (what `just test-integration` runs) uses the
    /// default thread count, so these tests run CONCURRENTLY against one
    /// database. A cleanup keyed on the module-wide `rust-test-prov-%` then
    /// deletes a SIBLING's fixtures between its seed and its assertions, and
    /// the failure surfaces far from its cause:
    ///
    ///   * deleting a sibling's users nulls `content_modified_by` on files
    ///     that survive (`ON DELETE SET NULL`), so a principal assertion
    ///     reads `None` while the row is plainly still there;
    ///   * deleting a sibling's files makes `copy_folder_tree` copy zero
    ///     files and fail on "fixture sanity".
    ///
    /// Both were observed, in one run, after this module grew to six tests.
    /// Every name a test writes therefore starts with its own scope, and the
    /// cleanup deletes nothing outside it.
    async fn test_pool(tag: &str) -> (Arc<PgPool>, String) {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        let scope = format!("{PREFIX}{tag}-");
        // Cleanup runs BEFORE seeding: a failed assertion skips the teardown,
        // and deleting the users is not enough to undo a leak —
        // `storage.files.created_by` is `ON DELETE SET NULL`, not CASCADE, so
        // a prior run's file rows outlive their owner and then collide on
        // `idx_files_unique_name_in_folder`. That is how this suite failed on
        // its second run before this existed.
        //
        // Files first (their touches cascade), then folders, then users.
        for stmt in [
            "DELETE FROM storage.files WHERE name LIKE $1",
            "DELETE FROM storage.folders WHERE name LIKE $1",
            "DELETE FROM auth.users WHERE username LIKE $1",
        ] {
            let _ = sqlx::query(stmt)
                .bind(format!("{scope}%"))
                .execute(&pool)
                .await;
        }
        (Arc::new(pool), scope)
    }

    fn repo(pool: Arc<PgPool>) -> FileBlobWriteRepository {
        FileBlobWriteRepository::new(
            pool,
            Arc::new(BlobHandler::new_stub()),
            Cache::builder().max_capacity(64).build(),
        )
    }

    /// A drive root to hang fixtures off, borrowed from the seeded instance.
    async fn seeded_root(pool: &PgPool) -> (Uuid, Uuid) {
        let (_, drive, root) = seeded_drive(pool).await;
        (root, drive)
    }

    /// A throw-away internal user. Two of these is what makes "the copier,
    /// not the source author" a real assertion rather than a tautology.
    async fn user(pool: &PgPool, scope: &str, tag: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role)
             VALUES ($1, $2, 'x', 'user') RETURNING id",
        )
        .bind(format!("{scope}{tag}"))
        .bind(format!("{scope}{tag}@example.test"))
        .fetch_one(pool)
        .await
        .expect("seed user")
    }

    /// A file row plus the touch its author would have left, written directly
    /// so each test starts from "someone already worked on this".
    async fn file_authored_by(
        pool: &PgPool,
        scope: &str,
        folder: Uuid,
        drive: Uuid,
        author: Uuid,
        name: &str,
    ) -> Uuid {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.files
                 (name, folder_id, drive_id, blob_hash, size, mime_type,
                  created_by, updated_by, content_modified_by)
             VALUES ($1, $2, $3, $4, 3, 'text/plain', $5, $5, $5)
             RETURNING id",
        )
        .bind(format!("{scope}{name}"))
        .bind(folder)
        .bind(drive)
        .bind(HASH_A)
        .bind(author)
        .fetch_one(pool)
        .await
        .expect("seed file");

        sqlx::query(
            "INSERT INTO storage.file_content_touches (file_id, user_id, touched_at)
             SELECT id, content_modified_by, content_modified_at
               FROM storage.files WHERE id = $1",
        )
        .bind(id)
        .execute(pool)
        .await
        .expect("seed touch");
        id
    }

    async fn content_principal(pool: &PgPool, file: Uuid) -> Option<Uuid> {
        sqlx::query_scalar("SELECT content_modified_by FROM storage.files WHERE id = $1")
            .bind(file)
            .fetch_one(pool)
            .await
            .expect("read content_modified_by")
    }

    /// This file's lanes, oldest first. Scoped to one file id, so other
    /// suites' concurrent writes cannot affect it.
    async fn lanes(pool: &PgPool, file: Uuid) -> Vec<(Uuid, DateTime<Utc>)> {
        sqlx::query_as(
            "SELECT user_id, touched_at FROM storage.file_content_touches
              WHERE file_id = $1 ORDER BY touched_at",
        )
        .bind(file)
        .fetch_all(pool)
        .await
        .expect("read touches")
    }

    /// An overwrite moves the principal to whoever did it AND leaves the
    /// previous author's lane standing. That second half is the whole feature:
    /// `content_modified_by` alone is last-writer-wins, so without the touch
    /// table Alice's work becomes unfindable the moment Bob saves.
    #[tokio::test]
    async fn an_overwrite_adds_a_lane_without_erasing_the_previous_one() {
        let (pool, scope) = test_pool("ovw").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let bob = user(&pool, &scope, "bob").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;

        repo(pool.clone())
            .swap_blob_hash(&file.to_string(), HASH_B, 9, None, bob, None)
            .await
            .expect("swap");

        assert_eq!(content_principal(&pool, file).await, Some(bob));
        let lanes = lanes(&pool, file).await;
        assert_eq!(
            lanes.iter().map(|(u, _)| *u).collect::<Vec<_>>(),
            vec![alice, bob],
            "both authors must keep a lane"
        );
    }

    /// The same person saving twice keeps ONE lane, with the later timestamp:
    /// the primary key plus `ON CONFLICT` is what stops an autosave storm from
    /// filling the table and from counting one file forty times.
    #[tokio::test]
    async fn repeated_saves_by_one_person_collapse_to_one_lane() {
        let (pool, scope) = test_pool("rep").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;
        let first = lanes(&pool, file).await[0].1;

        let r = repo(pool.clone());
        r.swap_blob_hash(&file.to_string(), HASH_B, 9, None, alice, None)
            .await
            .expect("swap");
        r.swap_blob_hash(&file.to_string(), HASH_A, 9, None, alice, None)
            .await
            .expect("swap again");

        let lanes = lanes(&pool, file).await;
        assert_eq!(lanes.len(), 1, "one row per (file, person)");
        assert_eq!(lanes[0].0, alice);
        assert!(lanes[0].1 > first, "the lane carries the LATEST change");
    }

    /// A losing compare-and-swap must write NONE of the three. Without the
    /// `WHERE matched` guard on the touch arm, a racer that changed nothing
    /// would still appear in the feed as having worked on the file.
    #[tokio::test]
    async fn a_failed_compare_and_swap_writes_neither_principal_nor_touch() {
        let (pool, scope) = test_pool("cas").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let bob = user(&pool, &scope, "bob").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;

        // A lost CAS surfaces as `PreconditionFailed`, not as an `Ok` with a
        // flag: the `matched` column is internal to the statement, and the
        // method converts it so a caller cannot ignore the mismatch.
        let err = repo(pool.clone())
            .swap_blob_hash(
                &file.to_string(),
                HASH_B,
                9,
                None,
                bob,
                Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            )
            .await
            .expect_err("a lost compare-and-swap must not report success");
        assert!(
            matches!(
                err.kind,
                crate::domain::errors::ErrorKind::PreconditionFailed
            ),
            "expected PreconditionFailed, got {err:?}"
        );

        let hash: String = sqlx::query_scalar("SELECT blob_hash FROM storage.files WHERE id = $1")
            .bind(file)
            .fetch_one(pool.as_ref())
            .await
            .expect("read blob_hash");
        assert_eq!(hash, HASH_A, "content must not have moved");
        assert_eq!(content_principal(&pool, file).await, Some(alice));
        assert_eq!(
            lanes(&pool, file)
                .await
                .iter()
                .map(|(u, _)| *u)
                .collect::<Vec<_>>(),
            vec![alice],
            "the losing racer must not claim a lane"
        );
    }

    /// Savers who all read the same content and save AT ONCE: one wins, the
    /// rest are told. The test above hands the statement a hash that is
    /// already stale; here it goes stale while the statements wait for each
    /// other's row lock, which is the case WebDAV's check-then-write lost
    /// (M2 phase E) and every `If-Match` door now leans on.
    #[tokio::test]
    async fn of_simultaneous_conditional_saves_exactly_one_lands() {
        let (pool, scope) = test_pool("cas-race").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let r = Arc::new(repo(pool.clone()));

        for round in 0..10 {
            let name = format!("race-{round}.txt");
            let file = file_authored_by(&pool, &scope, folder, drive, alice, &name).await;
            let savers: Vec<_> = (0..6)
                .map(|_| {
                    let r = r.clone();
                    tokio::spawn(async move {
                        r.swap_blob_hash(&file.to_string(), HASH_B, 9, None, alice, Some(HASH_A))
                            .await
                    })
                })
                .collect();
            let mut landed = 0;
            for saver in savers {
                match saver.await.expect("join") {
                    Ok(_) => landed += 1,
                    Err(e) => assert!(
                        matches!(e.kind, crate::domain::errors::ErrorKind::PreconditionFailed),
                        "a losing save must be a failed precondition: {e:?}"
                    ),
                }
            }
            assert_eq!(landed, 1, "round {round}: one save, not a lost update");
        }
    }

    // ── File versions (docs/architecture/file-versions.md) ──────────────
    //
    // The version row is written INSIDE `swap_blob_hash`'s statement, so its
    // guards (CAS, same-content, per-file cap) are SQL and only a real
    // database can show them.

    const HASH_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const HASH_D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    fn versioned_repo(pool: Arc<PgPool>, max_per_file: u32) -> FileBlobWriteRepository {
        repo(pool).with_version_policy(FileVersionPolicy {
            enabled: true,
            max_per_file,
        })
    }

    /// `(blob_hash, content_modified_by, superseded_by)`, newest first.
    async fn versions_of(pool: &PgPool, file: Uuid) -> Vec<(String, Option<Uuid>, Option<Uuid>)> {
        sqlx::query_as(
            "SELECT blob_hash, content_modified_by, superseded_by
               FROM storage.file_versions
              WHERE file_id = $1
              ORDER BY superseded_at DESC, id DESC",
        )
        .bind(file)
        .fetch_all(pool)
        .await
        .expect("read versions")
    }

    /// The bytes a save replaces are kept, credited to whoever wrote THEM
    /// (not the saver), and stamped with the saver as the one who replaced
    /// them. This is the row a restore later installs.
    #[tokio::test]
    async fn an_overwrite_keeps_the_replaced_content_as_a_version() {
        let (pool, scope) = test_pool("ver-keep").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let bob = user(&pool, &scope, "bob").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;

        versioned_repo(pool.clone(), 0)
            .swap_blob_hash(&file.to_string(), HASH_B, 9, None, bob, None)
            .await
            .expect("swap");

        assert_eq!(
            versions_of(&pool, file).await,
            vec![(HASH_A.to_string(), Some(alice), Some(bob))]
        );
        let (size, tenant_matches): (i64, bool) = sqlx::query_as(
            "SELECT v.size, v.tenant_id = f.tenant_id
               FROM storage.file_versions v JOIN storage.files f ON f.id = v.file_id
              WHERE v.file_id = $1",
        )
        .bind(file)
        .fetch_one(pool.as_ref())
        .await
        .expect("version row");
        assert_eq!(size, 3, "the OLD size, not the new one");
        assert!(tenant_matches, "a version belongs to its file's tenant");
    }

    /// Rewriting identical bytes changes nothing restorable, so no version —
    /// and the caller's surplus reference is released as before (the
    /// `manifest_refcount_mismatch` fix above), not parked in a duplicate
    /// version that would pin the content forever.
    #[tokio::test]
    async fn a_same_content_rewrite_keeps_no_version() {
        let (pool, scope) = test_pool("ver-same").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;

        versioned_repo(pool.clone(), 0)
            .swap_blob_hash(&file.to_string(), HASH_A, 3, None, alice, None)
            .await
            .expect("swap");
        assert!(versions_of(&pool, file).await.is_empty());
    }

    /// A lost compare-and-swap wrote nothing, so it must not keep a version
    /// either — otherwise a racer that changed nothing would leave a
    /// "previous version" identical to the current content.
    #[tokio::test]
    async fn a_failed_compare_and_swap_keeps_no_version() {
        let (pool, scope) = test_pool("ver-cas").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;

        versioned_repo(pool.clone(), 0)
            .swap_blob_hash(&file.to_string(), HASH_B, 9, None, alice, Some(HASH_C))
            .await
            .expect_err("lost CAS");
        assert!(versions_of(&pool, file).await.is_empty());
    }

    /// The per-file cap keeps the NEWEST versions, in the same statement as
    /// the insert: never one more than the cap, not even transiently.
    #[tokio::test]
    async fn the_per_file_cap_keeps_the_newest_versions() {
        let (pool, scope) = test_pool("ver-cap").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;
        let r = versioned_repo(pool.clone(), 2);
        for next in [HASH_B, HASH_C, HASH_D] {
            r.swap_blob_hash(&file.to_string(), next, 3, None, alice, None)
                .await
                .expect("swap");
        }
        let kept: Vec<String> = versions_of(&pool, file)
            .await
            .into_iter()
            .map(|(h, _, _)| h)
            .collect();
        assert_eq!(kept, vec![HASH_C.to_string(), HASH_B.to_string()]);
    }

    /// Upstream behaviour is preserved when the policy is off (and for
    /// every constructor that does not opt in).
    #[tokio::test]
    async fn no_version_is_kept_when_versioning_is_off() {
        let (pool, scope) = test_pool("ver-off").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;

        repo(pool.clone())
            .swap_blob_hash(&file.to_string(), HASH_B, 9, None, alice, None)
            .await
            .expect("swap");
        assert!(versions_of(&pool, file).await.is_empty());
    }

    /// Permanently deleting a file takes its history with it (FK cascade),
    /// and the row trigger releases each version's reference.
    #[tokio::test]
    async fn deleting_a_file_deletes_its_versions() {
        let (pool, scope) = test_pool("ver-del").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let file = file_authored_by(&pool, &scope, folder, drive, alice, "file.txt").await;
        let r = versioned_repo(pool.clone(), 0);
        r.swap_blob_hash(&file.to_string(), HASH_B, 9, None, alice, None)
            .await
            .expect("swap");
        assert_eq!(versions_of(&pool, file).await.len(), 1);

        r.delete_file(&file.to_string()).await.expect("delete");
        assert!(versions_of(&pool, file).await.is_empty());
    }

    /// A copy PRESERVES the content clock and its principal, and inherits the
    /// source's lanes — `storage.copy_file_satellites` arm 4/5, on the same
    /// argument its attached-blobs arm already makes: copying bytes does not
    /// make the copier their author. The copier gets no lane of their own;
    /// copying is file management, not authorship.
    ///
    /// Both halves matter. Without the preservation the pair reads "last
    /// changed just now, by nobody" (the clock defaults to `NOW()`, the
    /// principal to NULL); without the lanes the copy is invisible in the feed
    /// that the original is visible in.
    #[tokio::test]
    async fn a_copy_inherits_the_source_provenance_and_lanes() {
        let (pool, scope) = test_pool("cp").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let bob = user(&pool, &scope, "bob").await;
        let source = file_authored_by(&pool, &scope, folder, drive, alice, "source.txt").await;
        let source_lane = lanes(&pool, source).await[0].1;

        let copy = repo(pool.clone())
            .copy_file(
                &source.to_string(),
                None,
                Some(&format!("{scope}copy.txt")),
                None,
                bob,
            )
            .await
            .expect("copy");
        let copy_id: Uuid = copy.id().parse().expect("uuid");

        assert_eq!(
            content_principal(&pool, copy_id).await,
            Some(alice),
            "the author of the bytes, not whoever copied them"
        );
        let copy_lanes = lanes(&pool, copy_id).await;
        assert_eq!(
            copy_lanes.iter().map(|(u, _)| *u).collect::<Vec<_>>(),
            vec![alice],
            "the copy inherits the source's lanes and adds none"
        );
        assert_eq!(
            copy_lanes[0].1, source_lane,
            "and inherits the timestamp with them"
        );
        assert_eq!(
            content_principal(&pool, source).await,
            Some(alice),
            "the source is untouched"
        );
    }

    /// The CASCADING copy — a whole folder — must preserve provenance and
    /// lanes exactly as the single-file path does, because both go through
    /// `storage.copy_file_satellites`.
    ///
    /// This is the pin that matters most for regressions. `copy_folder_tree`
    /// is 170 lines of plpgsql that hands the function two arrays which must
    /// correspond POSITIONALLY; the single-file path passes one-element
    /// arrays and so cannot detect a pairing bug at all. Before this plan the
    /// folder path left `content_modified_by` NULL on every copied file and
    /// wrote no lanes, and nothing failed — the files looked right in every
    /// listing while being invisible in the feed.
    #[tokio::test]
    async fn a_folder_copy_carries_provenance_and_lanes_for_every_file() {
        let (pool, scope) = test_pool("tree").await;
        let (root, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let bob = user(&pool, &scope, "bob").await;

        // A source folder with one file authored by Alice.
        let src_folder: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, parent_id, drive_id, created_by, updated_by)
             VALUES ($1, $2, $3, $4, $4) RETURNING id",
        )
        .bind(format!("{scope}src"))
        .bind(root)
        .bind(drive)
        .bind(alice)
        .fetch_one(pool.as_ref())
        .await
        .expect("seed folder");
        let inner = file_authored_by(&pool, &scope, src_folder, drive, alice, "inner.txt").await;
        let inner_lane = lanes(&pool, inner).await[0].1;

        let result = repo(pool.clone())
            .copy_folder_tree(
                &src_folder.to_string(),
                Some(root.to_string()),
                Some(format!("{scope}dst")),
                None,
                alice,
            )
            .await
            .expect("copy tree");
        assert_eq!(result.files_copied, 1, "fixture sanity");

        // The copied file, found by its new parent rather than by name, so a
        // rename in the function cannot make this pass vacuously.
        let copied: Uuid = sqlx::query_scalar(
            "SELECT f.id FROM storage.files f
               JOIN storage.folders fo ON fo.id = f.folder_id
              WHERE fo.name = $1 AND NOT f.is_trashed",
        )
        .bind(format!("{scope}dst"))
        .fetch_one(pool.as_ref())
        .await
        .expect("find the copied file");
        assert_ne!(copied, inner, "a real copy, not the source");

        assert_eq!(
            content_principal(&pool, copied).await,
            Some(alice),
            "NULL here is the pre-plan behaviour; Bob here would be forged authorship"
        );
        let copied_lanes = lanes(&pool, copied).await;
        assert_eq!(
            copied_lanes.iter().map(|(u, _)| *u).collect::<Vec<_>>(),
            vec![alice],
            "the cascade must write lanes too, or the subtree is invisible in the feed"
        );
        assert_eq!(copied_lanes[0].1, inner_lane);
        assert!(
            !copied_lanes.iter().any(|(u, _)| *u == bob),
            "nobody is credited for copying"
        );
    }

    /// An upload credits the uploader in both, which is the create path's half
    /// of the same rule.
    #[tokio::test]
    async fn an_upload_credits_the_uploader() {
        let (pool, scope) = test_pool("up").await;
        let (folder, _) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;

        let saved = repo(pool.clone())
            .save_file_with_blob(
                format!("{scope}upload.txt"),
                Some(folder.to_string()),
                "text/plain".to_string(),
                HASH_A,
                3,
                alice,
                None,
            )
            .await
            .expect("save");
        let id: Uuid = saved.id().parse().expect("uuid");

        assert_eq!(content_principal(&pool, id).await, Some(alice));
        assert_eq!(
            lanes(&pool, id)
                .await
                .iter()
                .map(|(u, _)| *u)
                .collect::<Vec<_>>(),
            vec![alice]
        );
    }

    /// A client-asserted mtime dates the CONTENT, never the touch.
    ///
    /// Found on a sandbox, not by this suite: an uploaded photo did not appear
    /// in `/changes` at all. `content_modified_at` honours `X-OC-Mtime` — which
    /// every sync client and most photo uploads set — so a holiday photo wrote
    /// a 2019 touch and fell outside the feed's 90-day window the instant it
    /// arrived. The window is the feature's cheapest safety rail, and it was
    /// silently excluding the most common upload there is.
    ///
    /// Both halves matter here, which is why one test asserts both: the
    /// content clock must still obey the client (POSIX behaviour other
    /// surfaces depend on — see `rest_upload_source_mtime.hurl`), and the
    /// touch must ignore it in favour of when the server saw the write.
    #[tokio::test]
    async fn a_client_asserted_mtime_dates_the_content_not_the_touch() {
        let (pool, scope) = test_pool("mtime").await;
        let (folder, _) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;

        // 2019-01-01T00:00:00Z — a camera's idea of when the bytes were made.
        const ANCIENT: i64 = 1_546_300_800;
        let saved = repo(pool.clone())
            .save_file_with_blob(
                format!("{scope}photo.jpg"),
                Some(folder.to_string()),
                "image/jpeg".to_string(),
                HASH_A,
                3,
                alice,
                Some(ANCIENT),
            )
            .await
            .expect("save");
        let id: Uuid = saved.id().parse().expect("uuid");

        let content_at: DateTime<Utc> =
            sqlx::query_scalar("SELECT content_modified_at FROM storage.files WHERE id = $1")
                .bind(id)
                .fetch_one(pool.as_ref())
                .await
                .expect("read content_modified_at");
        assert_eq!(
            content_at.timestamp(),
            ANCIENT,
            "the content clock must still honour the client's mtime"
        );

        let lanes = lanes(&pool, id).await;
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].0, alice);
        assert!(
            lanes[0].1 > Utc::now() - Duration::hours(1),
            "the touch is when the SERVER saw the upload, not {content_at}: a feed \
             window cannot be moved by a camera's clock (got {})",
            lanes[0].1
        );
    }

    #[tokio::test]
    async fn save_file_on_conflict_rename_picks_next_free_candidate_and_skips_folders() {
        let (pool, scope) = test_pool("rename").await;
        let (folder, drive) = seeded_root(&pool).await;
        let alice = user(&pool, &scope, "alice").await;
        let r = repo(pool.clone());

        let base_name = format!("{scope}report.pdf");
        let first = r
            .save_file_with_blob_on_conflict(
                base_name.clone(),
                Some(folder.to_string()),
                "application/pdf".to_string(),
                HASH_A,
                10,
                alice,
                None,
                ConflictPolicy::Rename,
            )
            .await
            .expect("first save");
        assert_eq!(first.name(), base_name);

        // Create a folder occupying `report (2).pdf` to verify cross-table
        // collision avoidance steps over to `report (3).pdf`.
        let folder_clash = format!("{scope}report (2).pdf");
        sqlx::query(
            "INSERT INTO storage.folders (name, parent_id, drive_id, created_by, updated_by)
             VALUES ($1, $2, $3, $4, $4)",
        )
        .bind(&folder_clash)
        .bind(folder)
        .bind(drive)
        .bind(alice)
        .execute(pool.as_ref())
        .await
        .expect("seed folder clash");

        let second = r
            .save_file_with_blob_on_conflict(
                base_name.clone(),
                Some(folder.to_string()),
                "application/pdf".to_string(),
                HASH_B,
                20,
                alice,
                None,
                ConflictPolicy::Rename,
            )
            .await
            .expect("second save must step over both file and folder");
        assert_eq!(second.name(), format!("{scope}report (3).pdf"));

        sqlx::query("DELETE FROM storage.folders WHERE parent_id = $1 AND name = $2")
            .bind(folder)
            .bind(&folder_clash)
            .execute(pool.as_ref())
            .await
            .expect("cleanup folder clash");
    }
}
