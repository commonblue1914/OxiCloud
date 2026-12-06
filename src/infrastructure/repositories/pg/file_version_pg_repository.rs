//! PostgreSQL implementation of [`FileVersionRepository`].
//!
//! Rows are inserted only by `FileBlobWriteRepository::swap_blob_hash`;
//! this repository reads and removes them. Every removal goes through a
//! `DELETE` on `storage.file_versions`, whose per-row trigger releases the
//! version's blob reference, followed by `storage.file_versions_settle`,
//! which takes the bytes off the drive and owner counters. Row-level
//! security confines every statement to the caller's tenant.
//!
//! See `docs/architecture/file-versions.md`.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::application::ports::file_version_ports::{
    FileVersion, FileVersionRepository, VersionRetentionReport,
};
use crate::common::errors::DomainError;

type VersionRow = (
    Uuid,
    Uuid,
    String,
    i64,
    String,
    DateTime<Utc>,
    Option<Uuid>,
    DateTime<Utc>,
    Option<Uuid>,
);

const SELECT_COLUMNS: &str = "id, file_id, blob_hash, size, mime_type, content_modified_at, \
                              content_modified_by, superseded_at, superseded_by";

fn to_version(r: VersionRow) -> FileVersion {
    FileVersion {
        id: r.0,
        file_id: r.1,
        blob_hash: r.2,
        size: r.3.max(0) as u64,
        mime_type: r.4,
        content_modified_at: r.5,
        content_modified_by: r.6,
        superseded_at: r.7,
        superseded_by: r.8,
    }
}

fn db_err(op: &str, e: sqlx::Error) -> DomainError {
    DomainError::internal_error("FileVersions", format!("{op}: {e}"))
}

/// Charge `delta` bytes of version history to `drive_id` (and its personal
/// owner), then prune the oldest versions while the drive cap or the
/// owner's envelope is exceeded — `storage.file_versions_settle` — and
/// audit what was pruned.
///
/// Called by a save that kept a version (`delta` = its bytes), and with
/// `delta = 0` by the usage-delta hooks once a write has taken a drive or
/// an envelope over: the gates admit a write that fits beside current
/// content, and history gives way here, after the bytes have landed.
///
/// Best-effort like every usage delta: the counters are a cache the
/// `usage_reconcile` sweep recomputes, and the hourly
/// `file_versions_retention` job prunes the same way, so a failure is
/// logged, never returned to a write that has already succeeded.
pub async fn settle_versions(pool: &PgPool, drive_id: Uuid, delta: i64) {
    match sqlx::query_scalar::<_, i64>("SELECT storage.file_versions_settle($1, $2)")
        .bind(drive_id)
        .bind(delta)
        .fetch_one(pool)
        .await
    {
        Ok(pruned) if pruned > 0 => tracing::info!(
            target: "audit",
            event = "file_versions.pruned_for_quota",
            drive_id = %drive_id,
            pruned_bytes = pruned,
            "🗂️ oldest file versions pruned to keep the drive within its quota",
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            drive_id = %drive_id,
            delta,
            "file version usage settle failed (usage_reconcile will correct it): {e}"
        ),
    }
}

pub struct FileVersionPgRepository {
    pool: Arc<PgPool>,
}

impl FileVersionPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    /// Take `bytes` of history off a drive's counters (and prune if a cap
    /// is still exceeded). Returns bytes pruned for quota.
    async fn settle(&self, drive_id: Uuid, delta: i64) -> Result<i64, DomainError> {
        sqlx::query_scalar::<_, i64>("SELECT storage.file_versions_settle($1, $2)")
            .bind(drive_id)
            .bind(delta)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| db_err("settle", e))
    }

    /// Settle every `(drive, removed rows, removed bytes)` group a bulk
    /// delete returned. Returns (rows, bytes).
    async fn settle_groups(&self, groups: &[(Uuid, i64, i64)]) -> Result<(u64, u64), DomainError> {
        let mut rows = 0u64;
        let mut bytes = 0u64;
        for (drive_id, n, b) in groups {
            self.settle(*drive_id, -*b).await?;
            rows += (*n).max(0) as u64;
            bytes += (*b).max(0) as u64;
        }
        Ok((rows, bytes))
    }
}

#[async_trait]
impl FileVersionRepository for FileVersionPgRepository {
    async fn list(&self, file_id: Uuid) -> Result<Vec<FileVersion>, DomainError> {
        let rows: Vec<VersionRow> = sqlx::query_as(&format!(
            "SELECT {SELECT_COLUMNS} FROM storage.file_versions
              WHERE file_id = $1
              ORDER BY superseded_at DESC, id DESC"
        ))
        .bind(file_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| db_err("list", e))?;
        Ok(rows.into_iter().map(to_version).collect())
    }

    async fn get(
        &self,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<Option<FileVersion>, DomainError> {
        let row: Option<VersionRow> = sqlx::query_as(&format!(
            "SELECT {SELECT_COLUMNS} FROM storage.file_versions
              WHERE id = $1 AND file_id = $2"
        ))
        .bind(version_id)
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| db_err("get", e))?;
        Ok(row.map(to_version))
    }

    async fn delete(&self, file_id: Uuid, version_id: Uuid) -> Result<bool, DomainError> {
        let gone: Option<(Uuid, i64)> = sqlx::query_as(
            "DELETE FROM storage.file_versions v
               USING storage.files f
              WHERE v.id = $1 AND v.file_id = $2
                AND f.id = v.file_id AND f.tenant_id = v.tenant_id
             RETURNING f.drive_id, v.size",
        )
        .bind(version_id)
        .bind(file_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| db_err("delete", e))?;
        let Some((drive_id, size)) = gone else {
            return Ok(false);
        };
        // Best-effort, like every usage delta: the reconcile sweep is the
        // backstop, and the version is already gone.
        if let Err(e) = self.settle(drive_id, -size).await {
            tracing::warn!(%drive_id, "version delete settle failed: {e}");
        }
        Ok(true)
    }

    async fn apply_retention(
        &self,
        retention_days: u32,
        max_per_file: u32,
    ) -> Result<VersionRetentionReport, DomainError> {
        let mut report = VersionRetentionReport::default();

        // 1. Age. `superseded_at` is the server clock (never X-OC-Mtime),
        //    and the cutoff is computed by Postgres, so no app clock mixes
        //    into the comparison (`bug_job_run_timestamps_two_clocks`).
        if retention_days > 0 {
            let groups: Vec<(Uuid, i64, i64)> = sqlx::query_as(
                "WITH gone AS (
                     DELETE FROM storage.file_versions v
                       USING storage.files f
                      WHERE f.id = v.file_id AND f.tenant_id = v.tenant_id
                        AND v.superseded_at < NOW() - make_interval(days => $1)
                     RETURNING f.drive_id, v.size
                 )
                 SELECT drive_id, COUNT(*)::bigint, COALESCE(SUM(size), 0)::bigint
                   FROM gone GROUP BY drive_id",
            )
            .bind(retention_days as i32)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| db_err("retention by age", e))?;
            let (rows, bytes) = self.settle_groups(&groups).await?;
            report.expired_by_age = rows;
            report.bytes_released += bytes;
        }

        // 2. Per-file cap. The write path already enforces it on every
        //    new version; this catches a cap the operator LOWERED.
        if max_per_file > 0 {
            let groups: Vec<(Uuid, i64, i64)> = sqlx::query_as(
                "WITH ranked AS (
                     SELECT id, row_number() OVER (
                                PARTITION BY file_id
                                ORDER BY superseded_at DESC, id DESC) AS rn
                       FROM storage.file_versions
                 ), gone AS (
                     DELETE FROM storage.file_versions v
                       USING ranked r, storage.files f
                      WHERE v.id = r.id AND r.rn > $1
                        AND f.id = v.file_id AND f.tenant_id = v.tenant_id
                     RETURNING f.drive_id, v.size
                 )
                 SELECT drive_id, COUNT(*)::bigint, COALESCE(SUM(size), 0)::bigint
                   FROM gone GROUP BY drive_id",
            )
            .bind(max_per_file as i64)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| db_err("retention by count", e))?;
            let (rows, bytes) = self.settle_groups(&groups).await?;
            report.over_count_cap = rows;
            report.bytes_released += bytes;
        }

        // 3. Quota. Any drive over its cap, or personal drive whose owner
        //    is over the envelope, and that holds history: let the settle
        //    function prune oldest-first. Covers drift the write path
        //    could not see (a quota lowered by an admin, a file with
        //    history moved into a full drive).
        let over: Vec<Uuid> = sqlx::query_scalar(
            "SELECT d.id
               FROM storage.drives d
              WHERE EXISTS (SELECT 1 FROM storage.files f
                              JOIN storage.file_versions v
                                ON v.file_id = f.id AND v.tenant_id = f.tenant_id
                             WHERE f.drive_id = d.id)
                AND (
                     (d.quota_bytes IS NOT NULL AND d.used_bytes > d.quota_bytes)
                  OR (d.kind = 'personal' AND EXISTS (
                         SELECT 1 FROM storage.role_grants g
                           JOIN auth.users u ON u.id = g.subject_id
                          WHERE g.resource_type = 'drive' AND g.resource_id = d.id
                            AND g.role = 'owner' AND g.subject_type = 'user'
                            AND u.storage_quota_bytes > 0
                            AND u.storage_used_bytes > u.storage_quota_bytes))
                )",
        )
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| db_err("drives over quota", e))?;
        for drive_id in over {
            let pruned = self.settle(drive_id, 0).await?;
            report.pruned_for_quota_bytes += pruned.max(0) as u64;
        }

        // 4. Tenant quota (M2 phase B). The job runs once per tenant, in
        //    its scope; this prunes that tenant's oldest versions while it
        //    stores more than its quota — the catch-all for a pruning the
        //    write path could not run, and for a quota the operator
        //    lowered. A tenant without a quota returns 0 at once.
        let tenant_pruned: i64 =
            sqlx::query_scalar("SELECT storage.tenant_quota_prune(auth.current_tenant_id())")
                .fetch_one(self.pool.as_ref())
                .await
                .map_err(|e| db_err("tenant quota", e))?;
        report.pruned_for_quota_bytes += tenant_pruned.max(0) as u64;
        report.bytes_released += report.pruned_for_quota_bytes;

        Ok(report)
    }
}
