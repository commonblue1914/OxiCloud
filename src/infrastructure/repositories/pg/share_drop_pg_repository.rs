//! PostgreSQL side of an upload-only link's limits and provenance
//! (`storage.share_drops`, `storage.share_drop_uploads`; migration
//! `20261209000000_link_controls_and_drops.sql`).
//!
//! Both tables are tenant-scoped by row-level security: every statement
//! here sees and changes only the calling task's tenant's rows.
//!
//! **The counters are the reservation.** [`ShareDropPgRepository::reserve`]
//! is one conditional `UPDATE`: the row lock serialises concurrent
//! visitors, so two of them cannot both take the last slot or the last
//! bytes of a link's caps. A reservation that does not end in a stored
//! file is handed back with [`ShareDropPgRepository::release`].
//!
//! Design: `docs/architecture/public-links-and-drops.md`.

use std::sync::Arc;

use sqlx::PgPool;
use uuid::Uuid;

use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::pg_error;

pub struct ShareDropPgRepository {
    pool: Arc<PgPool>,
}

impl ShareDropPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn map_err(what: &str, e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend(
                "ShareDrop",
                format!("Database unavailable: {e}"),
            );
        }
        DomainError::database_error(format!("share drop {what}: {e}"))
    }

    fn size(size: u64) -> Result<i64, DomainError> {
        i64::try_from(size)
            .map_err(|_| DomainError::validation_error("file size out of range".to_string()))
    }

    /// Take one file slot and `size` bytes of the link's caps, if it has
    /// them and has not expired. `false` = the link has no room for this
    /// file (too large for the per-file cap, over the total, out of
    /// files, expired, or gone).
    pub async fn reserve(&self, share_id: Uuid, size: u64) -> Result<bool, DomainError> {
        let size = Self::size(size)?;
        let done = sqlx::query(
            "UPDATE storage.share_drops
                SET bytes_received = bytes_received + $2,
                    files_received = files_received + 1
              WHERE share_id = $1
                AND (expires_at IS NULL OR expires_at > now())
                AND $2 <= max_file_bytes
                AND (max_total_bytes IS NULL OR bytes_received + $2 <= max_total_bytes)
                AND (max_files IS NULL OR files_received < max_files)",
        )
        .bind(share_id)
        .bind(size)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("reserve", e))?;
        Ok(done.rows_affected() == 1)
    }

    /// Hand back a reservation whose file was not stored.
    pub async fn release(&self, share_id: Uuid, size: u64) -> Result<(), DomainError> {
        let size = Self::size(size)?;
        sqlx::query(
            "UPDATE storage.share_drops
                SET bytes_received = GREATEST(bytes_received - $2, 0),
                    files_received = GREATEST(files_received - 1, 0)
              WHERE share_id = $1",
        )
        .bind(share_id)
        .bind(size)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("release", e))?;
        Ok(())
    }

    /// Record which link a stored file arrived through.
    pub async fn record_upload(
        &self,
        share_id: Uuid,
        file_id: Uuid,
        size: u64,
    ) -> Result<(), DomainError> {
        let size = Self::size(size)?;
        sqlx::query(
            "INSERT INTO storage.share_drop_uploads (share_id, file_id, size_bytes)
             VALUES ($1, $2, $3)
             ON CONFLICT (file_id) DO NOTHING",
        )
        .bind(share_id)
        .bind(file_id)
        .bind(size)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("record", e))?;
        Ok(())
    }

    /// Whether the folder exists (for this tenant) and is not in the trash.
    pub async fn folder_accepts_uploads(&self, folder_id: Uuid) -> Result<bool, DomainError> {
        let live: Option<bool> =
            sqlx::query_scalar("SELECT NOT is_trashed FROM storage.folders WHERE id = $1")
                .bind(folder_id)
                .fetch_optional(self.pool.as_ref())
                .await
                .map_err(|e| Self::map_err("folder lookup", e))?;
        Ok(live.unwrap_or(false))
    }

    /// Whether the account exists (in this tenant) and is active.
    pub async fn user_is_active(&self, user_id: Uuid) -> Result<bool, DomainError> {
        let active: Option<bool> =
            sqlx::query_scalar("SELECT active FROM auth.users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(self.pool.as_ref())
                .await
                .map_err(|e| Self::map_err("user lookup", e))?;
        Ok(active.unwrap_or(false))
    }

    /// The link a file arrived through, if it arrived through one.
    pub async fn link_of_file(&self, file_id: Uuid) -> Result<Option<Uuid>, DomainError> {
        sqlx::query_scalar("SELECT share_id FROM storage.share_drop_uploads WHERE file_id = $1")
            .bind(file_id)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| Self::map_err("provenance lookup", e))
    }
}

#[cfg(feature = "integration_tests")]
// With the feature on, CI's `cargo test --tests` builds the lib as a plain
// dependency of the `tests/` binaries, where these helpers look unused.
#[allow(dead_code, unused_imports)]
mod integration_tests {
    //! The reservation against a real database. Each test owns its link
    //! (a fresh `storage.shares` row and its limits) and reads back only
    //! that row: these modules share one Postgres.
    use super::*;
    use crate::integration_test_support::test_db_url;
    use sqlx::postgres::PgPoolOptions;

    async fn pool() -> Arc<PgPool> {
        Arc::new(
            PgPoolOptions::new()
                .max_connections(8)
                .connect(&test_db_url())
                .await
                .expect("connect to integration-test PostgreSQL"),
        )
    }

    /// A drop on a folder that need not exist: the reservation never
    /// looks at the folder.
    async fn drop_link(
        pool: &PgPool,
        max_file: i64,
        max_total: Option<i64>,
        max_files: Option<i32>,
    ) -> Uuid {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.shares
               (item_id, item_name, item_type, token, created_at, created_by, permission)
             VALUES ($1, 'Inbox', 'folder', $2, 0, $3, 'upload_only') RETURNING id",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(Uuid::new_v4().to_string())
        .bind(Uuid::new_v4())
        .fetch_one(pool)
        .await
        .expect("seed link");
        sqlx::query(
            "INSERT INTO storage.share_drops (share_id, max_file_bytes, max_total_bytes, max_files)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(max_file)
        .bind(max_total)
        .bind(max_files)
        .execute(pool)
        .await
        .expect("seed limits");
        id
    }

    async fn counters(pool: &PgPool, id: Uuid) -> (i64, i32) {
        sqlx::query_as(
            "SELECT bytes_received, files_received FROM storage.share_drops WHERE share_id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("limits row")
    }

    async fn remove(pool: &PgPool, id: Uuid) {
        sqlx::query("DELETE FROM storage.shares WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .expect("cleanup");
    }

    /// Each cap refuses on its own, a refusal changes nothing, and a
    /// released reservation is room again.
    #[tokio::test]
    async fn each_cap_refuses_and_a_release_gives_the_room_back() {
        let pool = pool().await;
        let repo = ShareDropPgRepository::new(pool.clone());
        let id = drop_link(&pool, 40, Some(100), Some(3)).await;

        assert!(!repo.reserve(id, 41).await.unwrap(), "per-file cap");
        assert!(repo.reserve(id, 40).await.unwrap());
        assert!(repo.reserve(id, 40).await.unwrap());
        assert!(!repo.reserve(id, 21).await.unwrap(), "total cap: 20 left");
        assert_eq!(
            counters(&pool, id).await,
            (80, 2),
            "refusals reserved nothing"
        );
        assert!(repo.reserve(id, 20).await.unwrap(), "exactly what is left");
        assert!(!repo.reserve(id, 0).await.unwrap(), "file-count cap");

        repo.release(id, 20).await.unwrap();
        assert_eq!(counters(&pool, id).await, (80, 2));
        assert!(repo.reserve(id, 1).await.unwrap(), "released room is room");

        remove(&pool, id).await;
        assert!(
            !repo.reserve(id, 1).await.unwrap(),
            "a revoked link has no room"
        );
    }

    /// An expired link reserves nothing, whatever room it has.
    #[tokio::test]
    async fn an_expired_link_reserves_nothing() {
        let pool = pool().await;
        let repo = ShareDropPgRepository::new(pool.clone());
        let id = drop_link(&pool, 40, None, None).await;
        sqlx::query(
            "UPDATE storage.share_drops SET expires_at = now() - interval '1 second'
              WHERE share_id = $1",
        )
        .bind(id)
        .execute(pool.as_ref())
        .await
        .unwrap();
        assert!(!repo.reserve(id, 1).await.unwrap());
        remove(&pool, id).await;
    }

    /// Twenty visitors race for a link with room for three files: exactly
    /// three reservations succeed. The conditional UPDATE is the lock.
    #[tokio::test]
    async fn concurrent_visitors_cannot_overrun_the_caps() {
        let pool = pool().await;
        let repo = Arc::new(ShareDropPgRepository::new(pool.clone()));
        let id = drop_link(&pool, 10, Some(1_000), Some(3)).await;

        let mut tasks = Vec::new();
        for _ in 0..20 {
            let repo = repo.clone();
            tasks.push(tokio::spawn(
                async move { repo.reserve(id, 10).await.unwrap() },
            ));
        }
        let mut won = 0;
        for t in tasks {
            if t.await.unwrap() {
                won += 1;
            }
        }
        assert_eq!(won, 3);
        assert_eq!(counters(&pool, id).await, (30, 3));
        remove(&pool, id).await;
    }

    /// Provenance outlives the link (no foreign key to it) and goes with
    /// the file.
    #[tokio::test]
    async fn provenance_survives_revoking_the_link() {
        let pool = pool().await;
        let repo = ShareDropPgRepository::new(pool.clone());
        let id = drop_link(&pool, 40, None, None).await;
        let (_, drive_id, root) = crate::integration_test_support::seeded_drive(&pool).await;
        let hash = format!("{:0>64}", Uuid::new_v4().simple().to_string());
        sqlx::query("INSERT INTO storage.blobs (hash, size, ref_count) VALUES ($1, 5, 1)")
            .bind(&hash)
            .execute(pool.as_ref())
            .await
            .expect("seed blob");
        let file_id: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.files (name, folder_id, drive_id, blob_hash, size)
             VALUES ($1, $2, $3, $4, 5) RETURNING id",
        )
        .bind(format!("drop-prov-{}.txt", Uuid::new_v4().simple()))
        .bind(root)
        .bind(drive_id)
        .bind(&hash)
        .fetch_one(pool.as_ref())
        .await
        .expect("seed file");

        repo.record_upload(id, file_id, 5).await.unwrap();
        // Recording twice is harmless (a retried request).
        repo.record_upload(id, file_id, 5).await.unwrap();
        remove(&pool, id).await;
        assert_eq!(repo.link_of_file(file_id).await.unwrap(), Some(id));

        sqlx::query("DELETE FROM storage.files WHERE id = $1")
            .bind(file_id)
            .execute(pool.as_ref())
            .await
            .unwrap();
        assert_eq!(repo.link_of_file(file_id).await.unwrap(), None);
        sqlx::query("DELETE FROM storage.blobs WHERE hash = $1")
            .bind(&hash)
            .execute(pool.as_ref())
            .await
            .unwrap();
    }
}
