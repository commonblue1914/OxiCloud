//! PostgreSQL side of the tenant storage quota: `auth.tenants.storage_quota_bytes`
//! and the cached counters in `storage.tenant_usage`.
//!
//! The counters are kept by statement triggers on `storage.drives` and
//! `storage.file_versions` (migration `20261208000000_tenant_quotas.sql`),
//! so no write path calls this repository to account for bytes. What it
//! does: set or lift a quota, read usage for the admin views, and run the
//! pruning function. The upload gate reads the counters itself, in the
//! same single query as the drive and user checks
//! (`StorageUsageService::check_upload_quotas`).
//!
//! Design: `docs/architecture/storage-quotas.md` § Tenant quota.

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use crate::application::ports::tenant_quota_ports::{TenantQuotaPort, TenantStorage};
use crate::common::errors::DomainError;
use crate::domain::entities::tenant::TenantId;
use crate::infrastructure::repositories::pg::pg_error;

pub struct TenantQuotaPgRepository {
    pool: Arc<PgPool>,
}

impl TenantQuotaPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn map_err(what: &str, e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend(
                "TenantQuota",
                format!("Database unavailable: {e}"),
            );
        }
        DomainError::database_error(format!("tenant quota {what}: {e}"))
    }
}

/// After a write added bytes to `drive_id`: if the drive's tenant now
/// stores more than its quota, prune its oldest versions.
///
/// Best-effort, like the version settle it follows: a failure is logged
/// and left to the hourly `file_versions_retention` pass, which prunes the
/// same way. Never fails the write that called it — the write is done.
///
/// One round trip that, for a tenant without a quota, reads one missing
/// `storage.tenant_usage` row and returns.
pub async fn prune_tenant_of_drive(pool: &PgPool, drive_id: Uuid) {
    match sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT d.tenant_id, storage.tenant_quota_prune(d.tenant_id)
           FROM storage.drives d
          WHERE d.id = $1",
    )
    .bind(drive_id)
    .fetch_optional(pool)
    .await
    {
        Ok(Some((tenant_id, pruned))) if pruned > 0 => audit_pruned(tenant_id, pruned, "write"),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            drive_id = %drive_id,
            "tenant quota pruning after a write failed (file_versions_retention will retry): {e}"
        ),
    }
}

fn audit_pruned(tenant_id: Uuid, pruned: i64, trigger: &'static str) {
    tracing::info!(
        target: "audit",
        event = "tenancy.versions_pruned_for_quota",
        tenant_id = %tenant_id,
        pruned_bytes = pruned,
        trigger,
        "🗂️ oldest file versions pruned to keep the tenant within its storage quota",
    );
}

#[async_trait]
impl TenantQuotaPort for TenantQuotaPgRepository {
    async fn set_quota(
        &self,
        tenant: TenantId,
        quota_bytes: Option<i64>,
    ) -> Result<(), DomainError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Self::map_err("begin", e))?;
        let updated = sqlx::query("UPDATE auth.tenants SET storage_quota_bytes = $2 WHERE id = $1")
            .bind(tenant.0)
            .bind(quota_bytes)
            .execute(&mut *tx)
            .await
            .map_err(|e| Self::map_err("set", e))?
            .rows_affected();
        if updated == 0 {
            return Err(DomainError::not_found("Tenant", tenant.to_string()));
        }
        match quota_bytes {
            Some(_) => {
                // The counters start from the truth, not from zero: a
                // tenant that already stores data gets a quota measured
                // against what it stores.
                sqlx::query(
                    "INSERT INTO storage.tenant_usage (tenant_id) VALUES ($1)
                     ON CONFLICT (tenant_id) DO NOTHING",
                )
                .bind(tenant.0)
                .execute(&mut *tx)
                .await
                .map_err(|e| Self::map_err("create counters", e))?;
                sqlx::query("SELECT storage.tenant_usage_recompute($1)")
                    .bind(tenant.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| Self::map_err("recompute counters", e))?;
            }
            None => {
                // No quota, no counters: the triggers then match nothing
                // and the tenant's writes pay no counter cost.
                sqlx::query("DELETE FROM storage.tenant_usage WHERE tenant_id = $1")
                    .bind(tenant.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| Self::map_err("drop counters", e))?;
            }
        }
        tx.commit().await.map_err(|e| Self::map_err("commit", e))
    }

    async fn storage(&self, tenant: TenantId) -> Result<TenantStorage, DomainError> {
        let row: Option<(Option<i64>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT t.storage_quota_bytes, tu.used_bytes, tu.version_bytes
               FROM auth.tenants t
               LEFT JOIN storage.tenant_usage tu ON tu.tenant_id = t.id
              WHERE t.id = $1",
        )
        .bind(tenant.0)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("read", e))?;
        let Some((quota_bytes, used, versions)) = row else {
            return Err(DomainError::not_found("Tenant", tenant.to_string()));
        };
        let (used_bytes, version_bytes) = match (used, versions) {
            (Some(u), Some(v)) => (u, v),
            _ => sqlx::query_as::<_, (i64, i64)>(
                "SELECT (SELECT COALESCE(SUM(d.used_bytes), 0)::bigint
                           FROM storage.drives d WHERE d.tenant_id = $1),
                        (SELECT COALESCE(SUM(v.size), 0)::bigint
                           FROM storage.file_versions v WHERE v.tenant_id = $1)",
            )
            .bind(tenant.0)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| Self::map_err("measure", e))?,
        };
        Ok(TenantStorage {
            tenant,
            quota_bytes,
            used_bytes,
            version_bytes,
        })
    }

    async fn prune(&self, tenant: TenantId) -> Result<i64, DomainError> {
        let pruned: i64 = sqlx::query_scalar("SELECT storage.tenant_quota_prune($1)")
            .bind(tenant.0)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| Self::map_err("prune", e))?;
        if pruned > 0 {
            audit_pruned(tenant.0, pruned, "quota_set");
        }
        Ok(pruned)
    }
}

#[cfg(feature = "integration_tests")]
// See the other `integration_tests` modules: with the feature on, the lib
// is also built as a plain dependency of `tests/`, where these helpers
// look unused.
#[allow(dead_code, unused_imports)]
mod integration_tests {
    //! The SQL side of the tenant quota against a real database: the
    //! statement triggers keep `storage.tenant_usage` in step with the
    //! drives and versions, pruning takes the OLDEST versions across the
    //! tenant until it fits and never a file, and recompute repairs drift.
    //!
    //! Everything runs in ONE transaction, for a tenant created inside it,
    //! and is rolled back. No fixture outlives the test, and no other
    //! test's tenant ever has a quota: a quota on the shared default
    //! tenant would let this test prune other tests' versions.
    use super::*;
    use crate::integration_test_support::test_db_url;
    use sqlx::{Connection, PgConnection, Postgres, Transaction};

    async fn counters(tx: &mut Transaction<'_, Postgres>, tenant: Uuid) -> Option<(i64, i64)> {
        sqlx::query_as(
            "SELECT used_bytes, version_bytes FROM storage.tenant_usage WHERE tenant_id = $1",
        )
        .bind(tenant)
        .fetch_optional(&mut **tx)
        .await
        .unwrap()
    }

    async fn recompute(tx: &mut Transaction<'_, Postgres>, tenant: Uuid) -> Option<bool> {
        sqlx::query_scalar("SELECT storage.tenant_usage_recompute($1)")
            .bind(tenant)
            .fetch_one(&mut **tx)
            .await
            .unwrap()
    }

    async fn prune(tx: &mut Transaction<'_, Postgres>, tenant: Uuid) -> i64 {
        sqlx::query_scalar("SELECT storage.tenant_quota_prune($1)")
            .bind(tenant)
            .fetch_one(&mut **tx)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn triggers_prune_and_recompute_keep_a_tenant_within_its_quota() {
        let mut conn = PgConnection::connect(&test_db_url())
            .await
            .expect("connect to integration-test PostgreSQL");
        let mut tx = conn.begin().await.unwrap();
        let tenant = Uuid::new_v4();
        sqlx::query("INSERT INTO auth.tenants (id, slug, display_name) VALUES ($1, $2, $2)")
            .bind(tenant)
            .bind(format!("tq-{}", &tenant.to_string()[..8]))
            .execute(&mut *tx)
            .await
            .unwrap();
        // Every row below defaults to this tenant, as in a request.
        sqlx::query("SELECT set_config('oxicloud.tenant_id', $1, true)")
            .bind(tenant.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();

        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role,
                                     storage_quota_bytes, storage_used_bytes, active, is_external)
             VALUES ('tq-owner', 'tq-owner@example.test', NULL, 'user'::auth.userrole,
                     0, 0, TRUE, FALSE)
             RETURNING id",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let drive: Uuid =
            sqlx::query_scalar("INSERT INTO storage.drives (kind) VALUES ('shared') RETURNING id")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        let root: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, drive_id, created_by) VALUES ('tq', $1, $2)
             RETURNING id",
        )
        .bind(drive)
        .bind(owner)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE storage.drives SET root_folder_id = $2 WHERE id = $1")
            .bind(drive)
            .bind(root)
            .execute(&mut *tx)
            .await
            .unwrap();
        let hash = "e".repeat(64);
        sqlx::query("INSERT INTO storage.blobs (hash, size, ref_count) VALUES ($1, 100, 4)")
            .bind(&hash)
            .execute(&mut *tx)
            .await
            .unwrap();
        let file: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.files (name, folder_id, blob_hash, size, drive_id)
             VALUES ('f.txt', $1, $2, 100, $3) RETURNING id",
        )
        .bind(root)
        .bind(&hash)
        .bind(drive)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE storage.drives SET used_bytes = 100 WHERE id = $1")
            .bind(drive)
            .execute(&mut *tx)
            .await
            .unwrap();

        // No quota, no counters: a tenant without one pays nothing.
        assert_eq!(counters(&mut tx, tenant).await, None);
        assert_eq!(prune(&mut tx, tenant).await, 0);

        // Set a quota the way the repository does: the row, then a recompute.
        sqlx::query("UPDATE auth.tenants SET storage_quota_bytes = 200 WHERE id = $1")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO storage.tenant_usage (tenant_id) VALUES ($1)")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(recompute(&mut tx, tenant).await, Some(true));
        assert_eq!(counters(&mut tx, tenant).await, Some((100, 0)));

        // Three versions, oldest first, charged to the drive as the
        // version settle does. The triggers follow both counters.
        for (hours_ago, size) in [(3, 50i64), (2, 60), (1, 70)] {
            sqlx::query(
                "INSERT INTO storage.file_versions
                     (file_id, blob_hash, size, mime_type, content_modified_at, superseded_at)
                 VALUES ($1, $2, $3, 'text/plain', now(), now() - make_interval(hours => $4))",
            )
            .bind(file)
            .bind(&hash)
            .bind(size)
            .bind(hours_ago)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE storage.drives SET used_bytes = used_bytes + 180 WHERE id = $1")
            .bind(drive)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(counters(&mut tx, tenant).await, Some((280, 180)));

        // 80 over: the two OLDEST versions go (50 + 60 ≥ 80), the newest
        // stays, and the file is never touched.
        assert_eq!(prune(&mut tx, tenant).await, 110);
        let left: Vec<i64> = sqlx::query_scalar(
            "SELECT size FROM storage.file_versions WHERE file_id = $1 ORDER BY superseded_at",
        )
        .bind(file)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(left, vec![70]);
        assert_eq!(counters(&mut tx, tenant).await, Some((170, 70)));
        let drive_used: i64 =
            sqlx::query_scalar("SELECT used_bytes FROM storage.drives WHERE id = $1")
                .bind(drive)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(drive_used, 170);
        let file_size: i64 = sqlx::query_scalar("SELECT size FROM storage.files WHERE id = $1")
            .bind(file)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(file_size, 100);

        // Within the quota now: nothing more to prune.
        assert_eq!(prune(&mut tx, tenant).await, 0);

        // A lost adjustment is bounded drift: recompute restores it, and a
        // second recompute finds nothing to change.
        sqlx::query("UPDATE storage.tenant_usage SET used_bytes = 5 WHERE tenant_id = $1")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(recompute(&mut tx, tenant).await, Some(true));
        assert_eq!(counters(&mut tx, tenant).await, Some((170, 70)));
        assert_eq!(recompute(&mut tx, tenant).await, None);

        // Deleting the drive takes its bytes, and its versions', off.
        sqlx::query("DELETE FROM storage.drives WHERE id = $1")
            .bind(drive)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(counters(&mut tx, tenant).await, Some((0, 0)));

        tx.rollback().await.unwrap();
    }

    /// A quota row is the tenant's alone: another tenant's writes do not
    /// move it.
    #[tokio::test]
    async fn another_tenants_writes_leave_the_counters_alone() {
        let mut conn = PgConnection::connect(&test_db_url())
            .await
            .expect("connect to integration-test PostgreSQL");
        let mut tx = conn.begin().await.unwrap();
        let (quoted, other) = (Uuid::new_v4(), Uuid::new_v4());
        for t in [quoted, other] {
            sqlx::query(
                "INSERT INTO auth.tenants (id, slug, display_name, storage_quota_bytes)
                 VALUES ($1, $2, $2, CASE WHEN $1 = $3 THEN 1000 END)",
            )
            .bind(t)
            .bind(format!("tq-{}", &t.to_string()[..8]))
            .bind(quoted)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO storage.tenant_usage (tenant_id) VALUES ($1)")
            .bind(quoted)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("SELECT set_config('oxicloud.tenant_id', $1, true)")
            .bind(other.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO storage.drives (kind, used_bytes) VALUES ('shared', 999)")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(counters(&mut tx, quoted).await, Some((0, 0)));
        assert_eq!(counters(&mut tx, other).await, None);
        tx.rollback().await.unwrap();
    }
}
