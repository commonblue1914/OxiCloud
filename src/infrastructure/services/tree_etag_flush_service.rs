use sqlx::PgPool;
use std::sync::Arc;
use tracing::{debug, error, info, instrument};

use crate::infrastructure::repositories::pg::transaction_utils::retry_on_deadlock;

/// Background drainer for `storage.tree_etag_dirty` — the asynchronous half
/// of the tree-ETag bump (see migration `20260627000000_async_tree_etag_queue`).
///
/// The statement triggers on `storage.files` / `storage.folders` only append
/// "bump request" lpaths to the queue, taking zero folder-row locks, so any
/// number of concurrent uploads never conflict with each other. This service
/// turns those requests into actual `tree_modified_at` updates: every
/// `interval_ms` it drains the queue and bumps the deduplicated ancestor
/// closure in ONE batched UPDATE with deterministic id-order locking.
///
/// Correctness invariants this relies on:
///   * The drain (DELETE) and the bump (UPDATE) are one statement — one
///     transaction. A crash mid-flush rolls both back and the queue rows
///     survive; the first flush after startup drains any leftovers, so no
///     bump is ever lost (a lost bump means sync clients never discover
///     the change).
///   * Queue rows are dual-keyed (`lpath` captured at mutation time,
///     `folder_id` re-resolved at flush time) and the target set is the
///     UNION of both — so neither a folder deleted/moved away (captured
///     lpath wins) nor a folder re-rooted by a move inside the flush
///     window (resolved lpath wins) can lose its pending bump.
///   * The bump is monotonic per folder:
///     `GREATEST(NOW(), tree_modified_at + interval '1 second')`. Folder
///     ETags have whole-second granularity (`{id}-{epoch_seconds}`, see
///     `Folder::compute_etag`); two flushes inside the same wall-clock
///     second must still produce two distinct ETags or a client polling
///     between them would permanently miss the second change.
///   * The flusher locks victims in id order, so it cannot deadlock
///     against itself. It can still lose a race against a folder move's
///     descendant lpath cascade, which is why the statement runs under
///     [`retry_on_deadlock`]; a retried flush re-drains the intact queue,
///     invisible to users.
///   * It also carries deferred folder CONTENT-clock bumps. A file-side
///     content bump never waits for a folder row another transaction
///     holds; it enqueues the folder with `bump_content` set instead
///     (`storage.folder_content_bump_or_enqueue`, migration
///     `20261217180000_folder_content_bump_skip_locked`). The target folder
///     is always among the victims (its id resolves to its current lpath),
///     so its `content_modified_at` moves in the same UPDATE, to
///     `GREATEST(NOW(), content_modified_at)`: never backwards, and always
///     after the enqueuing transaction committed, which is when its row
///     became visible to this drain.
///   * The flusher is not the only writer of `tree_modified_at`: structural
///     folder changes bump their ancestor chain in the writing statement
///     (`storage.tree_etag_bump_or_enqueue`, migration
///     `20261107000001_tree_etag_immediate_folder_bumps`). That bump uses
///     `SKIP LOCKED` and never waits, so the flusher may wait on it but
///     not the reverse; anything it skips is enqueued and lands here.
pub struct TreeEtagFlushService {
    pool: Arc<PgPool>,
    interval_ms: u64,
}

/// Rows drained from the queue per statement. Bounds the lock footprint of
/// one flush under burst load (bulk trash purge, recursive copy); leftovers
/// are picked up by the in-tick drain loop or the next tick.
const DRAIN_BATCH: i64 = 5_000;

/// Max drain statements per tick, so a pathological backlog cannot
/// monopolise the maintenance connection forever within one tick.
const MAX_BATCHES_PER_TICK: u32 = 8;

impl TreeEtagFlushService {
    pub fn new(pool: Arc<PgPool>, interval_ms: u64) -> Self {
        Self {
            pool,
            // Floor the cadence so a misconfiguration can't busy-loop the
            // maintenance pool.
            interval_ms: interval_ms.max(100),
        }
    }

    /// Spawn the flush loop. Fire-and-forget: the loop logs and survives
    /// every error (an exited loop would silently freeze all folder ETags),
    /// and the first flush runs immediately to drain rows left over from a
    /// previous run.
    #[instrument(skip(self))]
    pub fn start_flush_job(&self) {
        let pool = self.pool.clone();
        let interval_ms = self.interval_ms;
        info!(
            "Starting tree-ETag flush job (every {}ms, batch {})",
            interval_ms, DRAIN_BATCH
        );
        // Platform sweep: the dirty queue holds folders of every tenant.
        tokio::spawn(crate::common::tenant_context::platform_scope(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(interval_ms));
            // If a flush overruns the interval, fire the next one a full
            // interval later instead of bursting to catch up.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                match Self::flush(&pool).await {
                    Ok((0, _)) => {}
                    Ok((drained, bumped)) => {
                        debug!(
                            "Tree-ETag flush: drained {} queue row(s), bumped {} folder(s)",
                            drained, bumped
                        );
                    }
                    Err(e) => {
                        error!("Tree-ETag flush failed (queue preserved, will retry): {e}");
                    }
                }
            }
        }));
    }

    /// Drain the dirty queue and bump the ancestor closure. Returns
    /// `(queue rows drained, folder rows bumped)` summed over the batches
    /// processed this tick.
    async fn flush(pool: &PgPool) -> Result<(i64, i64), sqlx::Error> {
        let mut total_drained = 0i64;
        let mut total_bumped = 0i64;

        for _ in 0..MAX_BATCHES_PER_TICK {
            let (drained, bumped) = retry_on_deadlock("tree_etag_flush", || {
                sqlx::query_as::<_, (i64, i64)>(
                    r#"
                    WITH drained AS (
                        DELETE FROM storage.tree_etag_dirty
                         WHERE id IN (SELECT id
                                        FROM storage.tree_etag_dirty
                                       ORDER BY id
                                       LIMIT $1)
                        RETURNING lpath, folder_id, drive_id, bump_content
                    ),
                    targets AS (
                        -- Captured chain: covers target folders deleted or
                        -- moved away since enqueue (the old location's
                        -- surviving ancestors still get their bump). drive_id
                        -- comes along so the victims walk can enforce
                        -- cross-drive isolation (D0-13).
                        SELECT lpath, drive_id FROM drained
                        UNION
                        -- Flush-time resolution: a folder MOVED since
                        -- enqueue had its subtree's lpaths rewritten, so
                        -- the captured lpath no longer matches it — its id
                        -- resolves to the CURRENT chain instead. Without
                        -- this, a bump queued just before a move would be
                        -- silently lost and sync clients would never
                        -- discover the change.
                        SELECT fo.lpath, fo.drive_id
                          FROM storage.folders fo
                          JOIN drained d ON fo.id = d.folder_id
                    ),
                    victims AS (
                        -- `lpath @> target` = the target folder itself plus
                        -- every ancestor (GiST-indexed). The `drive_id`
                        -- predicate prevents a numerically-overlapping
                        -- lpath in a SIBLING drive from spuriously matching
                        -- (D0-13). Rows from old queue entries (pre-M4) have
                        -- NULL `drive_id` — `IS NOT DISTINCT FROM` falls
                        -- back to pure lpath matching for those, preserving
                        -- the rollover semantics for any rows enqueued
                        -- between this migration committing and the
                        -- service restart.
                        SELECT f.id
                          FROM storage.folders f
                         WHERE EXISTS (
                             SELECT 1 FROM targets t
                              WHERE f.lpath @> t.lpath
                                AND (t.drive_id IS NULL
                                     OR f.drive_id = t.drive_id)
                         )
                         ORDER BY f.id
                           FOR NO KEY UPDATE
                    ),
                    bumped AS (
                        UPDATE storage.folders f
                           SET tree_modified_at =
                                   GREATEST(NOW(), f.tree_modified_at + interval '1 second'),
                               -- Deferred entry-list bumps (see the struct
                               -- doc). Only the queued folder itself, never
                               -- its ancestors: the content clock is not a
                               -- rollup.
                               content_modified_at = CASE
                                   WHEN f.id IN (SELECT folder_id
                                                   FROM drained
                                                  WHERE bump_content)
                                   THEN GREATEST(NOW(), f.content_modified_at)
                                   ELSE f.content_modified_at
                               END
                          FROM victims v
                         WHERE f.id = v.id
                        RETURNING f.id
                    )
                    SELECT (SELECT COUNT(*) FROM drained)::bigint,
                           (SELECT COUNT(*) FROM bumped)::bigint
                    "#,
                )
                .bind(DRAIN_BATCH)
                .fetch_one(pool)
            })
            .await?;

            total_drained += drained;
            total_bumped += bumped;
            if drained < DRAIN_BATCH {
                break;
            }
        }

        Ok((total_drained, total_bumped))
    }
}

#[cfg(feature = "integration_tests")]
// See the other `integration_tests` modules: with the feature on, the lib
// is also built as a plain dependency of `tests/`, where these helpers
// look unused.
#[allow(dead_code, unused_imports)]
mod deferred_content_bump_tests {
    //! Regression (Dec 2026 benchmark): the folder content clock's file-side
    //! trigger UPDATEd the parent folder row and held its lock until commit,
    //! so parallel uploads into ONE folder ran one at a time (276 files/s
    //! for one user, against 710 for 16 users in 16 folders). The trigger
    //! now skips a held row and defers its bump to this flusher
    //! (migration 20261217180000). This pins both halves against a real
    //! database: the second writer does not wait, and its bump still lands.
    //!
    //! `flush` drains the WHOLE queue, other tests' rows included, exactly
    //! as the running service does. Nothing here asserts on those rows, and
    //! no other test flushes, so the only effect on a sibling is a bump it
    //! would have got from a running server anyway.
    use super::*;
    use crate::integration_test_support::{ensure_clean_test_db, seeded_drive, test_db_url};
    use chrono::{DateTime, Utc};
    use sqlx::postgres::PgPoolOptions;
    use uuid::Uuid;

    const PREFIX: &str = "rust-test-content-defer-";

    /// Insert a file the way an upload does as far as the triggers can
    /// tell: one INSERT statement into the folder.
    async fn insert_file<'e, E: sqlx::PgExecutor<'e>>(
        exec: E,
        name: &str,
        folder: Uuid,
        drive: Uuid,
        user: Uuid,
    ) -> Result<(), sqlx::Error> {
        // `storage.files.blob_hash` has no FK, so a fixture needs no blob.
        sqlx::query(
            "INSERT INTO storage.files
                 (name, folder_id, drive_id, blob_hash, size, mime_type,
                  created_by, updated_by, content_modified_by)
             VALUES ($1, $2, $3, repeat('e', 64), 1, 'text/plain', $4, $4, $4)",
        )
        .bind(name)
        .bind(folder)
        .bind(drive)
        .bind(user)
        .execute(exec)
        .await
        .map(|_| ())
    }

    async fn content_clock(pool: &PgPool, folder: Uuid) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT content_modified_at FROM storage.folders WHERE id = $1")
            .bind(folder)
            .fetch_one(pool)
            .await
            .expect("read content clock")
    }

    #[tokio::test]
    async fn an_upload_into_a_held_folder_does_not_wait_and_its_bump_is_flushed() {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        let pool = Arc::new(pool);

        // Clear before seeding: a failed assertion skips the teardown.
        sqlx::query("DELETE FROM storage.folders WHERE name LIKE $1")
            .bind(format!("{PREFIX}%"))
            .execute(pool.as_ref())
            .await
            .expect("clear leftovers");

        let (user, drive, root) = seeded_drive(&pool).await;
        let folder: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, parent_id, drive_id, created_by, updated_by)
             VALUES ($1, $2, $3, $4, $4) RETURNING id",
        )
        .bind(format!("{PREFIX}{}", &Uuid::new_v4().to_string()[..8]))
        .bind(root)
        .bind(drive)
        .bind(user)
        .fetch_one(pool.as_ref())
        .await
        .expect("seed folder");

        // Upload A takes the immediate path and keeps its transaction open,
        // so it holds the folder row as a slow upload's commit would.
        let mut a = pool.begin().await.expect("begin upload A");
        insert_file(&mut *a, "a.txt", folder, drive, user)
            .await
            .expect("upload A");
        let a_now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *a)
            .await
            .expect("A's clock");

        // Upload B into the same folder must not wait for A.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            insert_file(pool.as_ref(), "b.txt", folder, drive, user),
        )
        .await
        .expect("upload B waited for upload A's lock on the folder row")
        .expect("upload B");
        let b_committed: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(pool.as_ref())
            .await
            .expect("DB clock");

        let deferred: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM storage.tree_etag_dirty
                             WHERE folder_id = $1 AND bump_content)",
        )
        .bind(folder)
        .fetch_one(pool.as_ref())
        .await
        .expect("read queue");
        assert!(deferred, "upload B's skipped content bump was not queued");

        // A free row is still bumped in the writer's own statement, to the
        // writer's NOW(): the single-writer case is unchanged.
        a.commit().await.expect("commit upload A");
        assert_eq!(
            content_clock(&pool, folder).await,
            a_now,
            "upload A did not bump the folder in its own statement"
        );

        // The flusher lands B's bump after B committed.
        TreeEtagFlushService::flush(&pool).await.expect("flush");
        let flushed = content_clock(&pool, folder).await;
        assert!(
            flushed >= b_committed,
            "content clock {flushed} predates upload B's commit {b_committed}: \
             a reader could see B's file under a clock it already saw"
        );

        sqlx::query("DELETE FROM storage.folders WHERE id = $1")
            .bind(folder)
            .execute(pool.as_ref())
            .await
            .expect("cleanup");
        sqlx::query("DELETE FROM storage.tree_etag_dirty WHERE folder_id = $1")
            .bind(folder)
            .execute(pool.as_ref())
            .await
            .expect("cleanup queue");
    }
}
