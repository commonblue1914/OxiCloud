//! Background drainer for `storage.search_index_dirty` — the asynchronous
//! half of content indexing (see migration `20260701000000_content_search_index`).
//!
//! The statement triggers on `storage.files` only append "index me" requests
//! to the queue, taking zero locks on user write paths. This worker turns the
//! requests into Tantivy mutations: every `interval_ms` it drains a batch,
//! re-reads the CURRENT file state (the queue row is a hint, not a payload),
//! extracts text once per unique blob, applies one batched Tantivy commit and
//! only then deletes the processed queue rows.
//!
//! Correctness invariants:
//!   * At-least-once: queue rows are deleted AFTER the Tantivy commit. A
//!     crash in between re-processes the batch — harmless, upserts are
//!     idempotent (delete_term + add_document keyed by file_id).
//!   * Deletes are selected by exact id (`id = ANY(...)`), never by range —
//!     a transaction that began before our SELECT can commit a smaller id
//!     afterwards, and a range delete would discard it unprocessed.
//!   * Latest-op-wins per file within a batch; the authoritative state is
//!     re-fetched from `storage.files` at drain time anyway (a file trashed
//!     after its 'upsert' was queued simply turns into a delete).
//!   * Extraction is keyed by blob hash (content-addressed): N files sharing
//!     a blob cost ONE extraction, renames/moves cost zero re-extraction.
//!     Terminal outcomes (ok/empty/failed/too_large) are cached in
//!     `storage.blob_extracted_text`; transient blob-read errors store
//!     nothing so the next event retries.
//!
//! Resource budget: single worker, one extraction at a time inside
//! `spawn_blocking`, single-threaded Tantivy writer — the pipeline trickles
//! along on the maintenance pool and never competes with request latency.
//!
//! Tenants (M3 phase A): the queue, the files and the extraction cache are
//! tenant-scoped tables, and blobs live in per-tenant namespaces. Each tick
//! finds the active tenants with queued rows (a platform-scope read of the
//! queue, pure SQL) and drains each one inside that tenant's scope, so every
//! row it reads or writes and every blob it opens is that tenant's alone,
//! and every document it indexes carries that tenant's id. Suspended
//! tenants are skipped, as the job scheduler skips them: their rows wait.
//! Single-tenant mode takes the same path with the default tenant.
//!
//! OCR (M3 phase B, optional): with `OXICLOUD_CONTENT_EXTRACTOR=tika` and
//! the tenant's switch on (`OcrSettingService::effective`, read inside the
//! tenant's scope), files the built-in extractor cannot read go to an
//! Apache Tika server: images and legacy formats always, PDFs and office
//! documents only when the built-in extractor found no text in them. A
//! Tika verdict is cached under its own extractor version, so it never
//! hides behind, or is hidden by, the built-in one. Tika being down is
//! never recorded: the file is queued again with a backoff
//! (`not_before`), and a circuit breaker stops calling Tika for
//! [`TIKA_DOWN_PAUSE`] after a failure. Each batch makes at most
//! [`MAX_OCR_PER_BATCH`] Tika calls and leaves the rest of its rows in the
//! queue, so one tenant's backlog of scans cannot hold up the others.
//! When OCR comes on for a tenant, its existing files are queued once
//! (`queue_ocr_backfills`). Design: `docs/architecture/content-extraction.md`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use tracing::{debug, error, info, instrument, warn};
use uuid::Uuid;

use crate::application::ports::ocr_setting_ports::ocr_default_for_mode;
use crate::application::services::ocr_setting_service::OcrSettingService;
use crate::common::tenant_context;
use crate::domain::entities::tenant::TenantId;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::document_format;
use crate::infrastructure::services::search_index::tantivy_content_index::{
    EXTRACTOR_VERSION, IndexDocRecord, TIKA_EXTRACTOR_VERSION, TantivyContentIndex,
};
use crate::infrastructure::services::search_index::text_extractor::{self, ExtractedText};
use crate::infrastructure::services::search_index::tika_client::{TikaClient, TikaOutcome};

/// A drain error: database, or the tenant's OCR switch unreadable.
type DrainError = Box<dyn std::error::Error + Send + Sync>;

/// Queue rows drained per batch. Each row may cost a blob read + extraction,
/// so this is far smaller than the tree-etag drain batch.
const DRAIN_BATCH: i64 = 256;

/// Max batches per tick so a huge backlog (initial reseed) cannot monopolise
/// the maintenance connection within one tick.
const MAX_BATCHES_PER_TICK: u32 = 4;

/// Stored preview head per document (snippet source).
const PREVIEW_BYTES: usize = 16 * 1024;

/// Ticks between `blob_extracted_text` orphan sweeps (~1 h at the default
/// 1.5 s interval).
const ORPHAN_SWEEP_TICKS: u64 = 2400;

/// Backoff before the supervisor restarts the drain loop after an abnormal
/// exit (a panic). Long enough that a tight crash-loop can't busy-spin, short
/// enough that indexing resumes promptly.
const WORKER_RESTART_BACKOFF_SECS: u64 = 5;

/// Tika calls per batch. OCR takes seconds per page, so a batch stops
/// there and leaves its remaining rows queued: the next tenant gets its
/// turn within the same tick.
const MAX_OCR_PER_BATCH: usize = 8;

/// After Tika fails to answer, no file is sent to it for this long; files
/// that need it meanwhile are queued again with a backoff.
const TIKA_DOWN_PAUSE: Duration = Duration::from_secs(30);

/// Ticks between passes that queue a tenant's existing files for OCR
/// (~30 s at the default 1.5 s interval). The first tick runs one.
const OCR_BACKFILL_TICKS: u64 = 20;

/// Retry delay after `attempts` failed tries: 5 s doubling, capped at one
/// hour (OpenCloud's postprocessing backoff, without its attempt limit:
/// an outage is not the file's fault).
fn retry_delay_secs(attempts: i32) -> i64 {
    let exp = attempts.clamp(0, 10) as u32;
    (5_i64 << exp).min(3600)
}

/// The OCR extractor of a server that runs one.
pub struct OcrExtractor {
    pub tika: TikaClient,
    /// Each tenant's switch, read inside its scope.
    pub setting: Arc<OcrSettingService>,
}

pub struct ContentIndexWorker {
    maintenance_pool: Arc<PgPool>,
    dedup: Arc<BlobHandler>,
    index: Arc<TantivyContentIndex>,
    interval_ms: u64,
    max_extract_file_bytes: u64,
    max_text_bytes: usize,
    ocr: Option<OcrExtractor>,
    /// Circuit breaker: no Tika call before this instant.
    tika_down_until: Mutex<Option<Instant>>,
}

/// A cached extraction row.
#[derive(Debug, Clone)]
struct CachedText {
    text: Option<String>,
    status: String,
    extractor: String,
}

/// What to do for one file's content.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Plan {
    /// No extractor for it: indexed by name.
    Skip,
    /// A cached result decides.
    Cached(Option<String>),
    /// Over the size limit: record that, index by name.
    TooLarge,
    /// The built-in extractor alone.
    Basic,
    /// The built-in extractor, then OCR if it found no text.
    BasicThenOcr,
    /// OCR alone.
    Ocr,
}

/// Decide what one file needs. `basic`: the built-in extractor reads its
/// format. `ocr`: its tenant has OCR on and the format is an OCR
/// candidate. Pure, so every branch is pinned by a unit test.
fn plan_for(basic: bool, ocr: bool, too_large: bool, cached: Option<&CachedText>) -> Plan {
    if !basic && !ocr {
        return Plan::Skip;
    }
    if let Some(row) = cached {
        return match row.status.as_str() {
            "ok" => Plan::Cached(Some(row.text.clone().unwrap_or_default())),
            "too_large" => Plan::Cached(None),
            // Tika's own "no text" or "failed": final for its version.
            _ if row.extractor == TIKA_EXTRACTOR_VERSION => Plan::Cached(None),
            // The built-in extractor's "no text" or "failed" is what OCR
            // is for: a scanned PDF reads as empty.
            _ if ocr && !too_large => Plan::Ocr,
            _ => Plan::Cached(None),
        };
    }
    if too_large {
        return Plan::TooLarge;
    }
    match (basic, ocr) {
        (true, true) => Plan::BasicThenOcr,
        (true, false) => Plan::Basic,
        (false, true) => Plan::Ocr,
        (false, false) => Plan::Skip,
    }
}

/// What the built-in extractor did with a blob.
enum BasicResult {
    Text(String),
    /// Empty or failed, recorded.
    NoText,
    /// Not read (blob read failure): nothing recorded.
    NotRead,
}

/// What one file's content came to in this batch.
#[derive(Debug, Clone)]
enum Resolved {
    Content(Option<String>),
    /// Tika is down: index the name now, queue the file again later.
    RetryLater,
}

impl ContentIndexWorker {
    pub fn new(
        maintenance_pool: Arc<PgPool>,
        dedup: Arc<BlobHandler>,
        index: Arc<TantivyContentIndex>,
        interval_ms: u64,
        max_extract_file_bytes: u64,
        max_text_bytes: usize,
    ) -> Self {
        Self {
            maintenance_pool,
            dedup,
            index,
            // Floor the cadence so a misconfiguration can't busy-loop the
            // maintenance pool.
            interval_ms: interval_ms.max(200),
            max_extract_file_bytes,
            max_text_bytes,
            ocr: None,
            tika_down_until: Mutex::new(None),
        }
    }

    /// Add the OCR extractor (`OXICLOUD_CONTENT_EXTRACTOR=tika`).
    pub fn with_ocr(mut self, ocr: OcrExtractor) -> Self {
        self.ocr = Some(ocr);
        self
    }

    /// Spawn the indexing loop, supervised. The drain loop logs and survives
    /// every *operational* error (a failed drain just retries next tick), but a
    /// panic in the loop body would otherwise kill the task and silently freeze
    /// the index while the dirty queue grows unbounded. The supervisor restarts
    /// the loop after a panic (with backoff) so indexing self-heals. The first
    /// drain runs immediately to absorb rows left over from a previous run or
    /// the migration backfill.
    #[instrument(skip(self))]
    pub fn start(self, needs_reseed: bool) {
        info!(
            "Starting content-index worker (every {}ms, batch {}, reseed: {}, ocr: {})",
            self.interval_ms,
            DRAIN_BATCH,
            needs_reseed,
            self.ocr.is_some()
        );
        let worker = Arc::new(self);
        tokio::spawn(async move {
            // Reseed/version cleanup runs once, not on every restart.
            if let Err(e) = worker.prepare(needs_reseed).await {
                error!("Content-index prepare failed (continuing with queue as-is): {e}");
            }

            // run_loop() never returns under normal operation, so any exit is
            // abnormal: a panic surfaces as a JoinError; a plain return would
            // be a logic bug. Either way, log loudly and restart.
            loop {
                let w = worker.clone();
                match tokio::spawn(async move { w.run_loop().await }).await {
                    Ok(()) => error!(
                        "Content-index drain loop returned unexpectedly; \
                         restarting in {WORKER_RESTART_BACKOFF_SECS}s"
                    ),
                    Err(e) if e.is_panic() => error!(
                        "Content-index drain loop panicked ({e}); \
                         restarting in {WORKER_RESTART_BACKOFF_SECS}s"
                    ),
                    Err(_) => return, // task cancelled — runtime shutting down
                }
                tokio::time::sleep(std::time::Duration::from_secs(WORKER_RESTART_BACKOFF_SECS))
                    .await;
            }
        });
    }

    /// The perpetual drain loop. Extracted from [`start`](Self::start) so the
    /// supervisor can run it in a child task and restart it after a panic.
    async fn run_loop(&self) {
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(self.interval_ms));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ticks: u64 = 0;
        loop {
            ticker.tick().await;
            if self.ocr.is_some() && ticks.is_multiple_of(OCR_BACKFILL_TICKS) {
                self.queue_ocr_backfills().await;
            }
            self.drain_tick().await;

            ticks += 1;
            if ticks.is_multiple_of(ORPHAN_SWEEP_TICKS) {
                self.sweep_orphaned_text().await;
            }
        }
    }

    /// One tick: every active tenant with queued rows gets up to
    /// [`MAX_BATCHES_PER_TICK`] batches, each drained inside that tenant's
    /// scope. A tenant whose drain fails keeps its rows and does not hold
    /// up the others.
    async fn drain_tick(&self) {
        let tenants = match tenant_context::platform_scope(self.tenants_with_work()).await {
            Ok(tenants) => tenants,
            Err(e) => {
                error!("Content-index drain: listing tenants failed (will retry): {e}");
                return;
            }
        };
        for tenant in tenants {
            tenant_context::scope(tenant, async {
                for _ in 0..MAX_BATCHES_PER_TICK {
                    match self.drain_once(tenant).await {
                        Ok(0) => break,
                        Ok(drained) => {
                            debug!(
                                %tenant,
                                "Content-index drain: processed {drained} queue row(s)"
                            );
                            if drained < DRAIN_BATCH as usize {
                                break;
                            }
                        }
                        Err(e) => {
                            error!(
                                %tenant,
                                "Content-index drain failed (queue preserved, will retry): {e}"
                            );
                            break;
                        }
                    }
                }
            })
            .await;
        }
    }

    /// Active tenants with at least one queued row. Platform scope: it reads
    /// the queue across tenants and names them, nothing more.
    async fn tenants_with_work(&self) -> Result<Vec<TenantId>, sqlx::Error> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT t.id FROM auth.tenants t
              WHERE t.state = 'active'
                AND EXISTS (SELECT 1 FROM storage.search_index_dirty d
                             WHERE d.tenant_id = t.id
                               AND (d.not_before IS NULL OR d.not_before <= now()))
              ORDER BY t.id",
        )
        .fetch_all(self.maintenance_pool.as_ref())
        .await?;
        Ok(ids.into_iter().map(TenantId).collect())
    }

    /// Spawn the discard-only janitor used when content search is DISABLED:
    /// the triggers are always installed, so something must keep the queue
    /// from growing unboundedly. Re-enabling the feature reseeds from scratch
    /// (index version marker), so discarding here loses nothing.
    pub fn start_drain_only_janitor(maintenance_pool: Arc<PgPool>) {
        info!("Content search disabled — starting queue janitor (discard-only)");
        // Platform sweep: the queue holds rows of every tenant.
        tokio::spawn(crate::common::tenant_context::platform_scope(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if let Err(e) = sqlx::query("DELETE FROM storage.search_index_dirty")
                    .execute(maintenance_pool.as_ref())
                    .await
                {
                    error!("Content-search queue janitor failed: {e}");
                }
            }
        }));
    }

    /// Startup housekeeping: drop extraction rows from other extractor
    /// versions (the reseed re-extracts them) and, when the on-disk index was
    /// wiped, re-enqueue every live file. Platform scope: both statements
    /// cover every tenant, and the reseed names each row's tenant itself.
    async fn prepare(&self, needs_reseed: bool) -> Result<(), sqlx::Error> {
        tenant_context::platform_scope(self.prepare_all_tenants(needs_reseed)).await
    }

    async fn prepare_all_tenants(&self, needs_reseed: bool) -> Result<(), sqlx::Error> {
        let dropped = sqlx::query(
            "DELETE FROM storage.blob_extracted_text WHERE extractor <> ALL($1::text[])",
        )
        .bind(&[EXTRACTOR_VERSION, TIKA_EXTRACTOR_VERSION][..])
        .execute(self.maintenance_pool.as_ref())
        .await?
        .rows_affected();
        if dropped > 0 {
            info!("Dropped {dropped} extraction row(s) from a previous extractor version");
        }

        if self.ocr.is_none() {
            // This run sends nothing to OCR, so files arriving now are read
            // by the built-in extractor alone: whenever OCR comes back,
            // every tenant that has it on must be queued again.
            sqlx::query(
                "UPDATE storage.tenant_ocr_settings SET backfill_queued_at = NULL
                  WHERE backfill_queued_at IS NOT NULL",
            )
            .execute(self.maintenance_pool.as_ref())
            .await?;
        }

        if needs_reseed {
            let queued = sqlx::query(
                "INSERT INTO storage.search_index_dirty (file_id, op, tenant_id)
                 SELECT id, 'upsert', tenant_id FROM storage.files WHERE NOT is_trashed",
            )
            .execute(self.maintenance_pool.as_ref())
            .await?
            .rows_affected();
            info!("Content-index reseed: queued {queued} file(s) for indexing");
        }
        Ok(())
    }

    /// Queue the existing files of every tenant that has OCR on and has
    /// not been queued yet (OCR just turned on, or Tika newly configured).
    /// Platform scope to find them; each tenant's own scope to queue.
    async fn queue_ocr_backfills(&self) {
        let default_on = ocr_default_for_mode(tenant_context::is_multi_tenant());
        let due = sqlx::query_scalar::<_, Uuid>(
            "SELECT t.id FROM auth.tenants t
               LEFT JOIN storage.tenant_ocr_settings s ON s.tenant_id = t.id
              WHERE t.state = 'active'
                AND s.backfill_queued_at IS NULL
                AND COALESCE(s.enabled, $1)
              ORDER BY t.id",
        )
        .bind(default_on)
        .fetch_all(self.maintenance_pool.as_ref());
        let due = match tenant_context::platform_scope(due).await {
            Ok(due) => due,
            Err(e) => {
                error!("OCR backfill: listing tenants failed (will retry): {e}");
                return;
            }
        };
        for id in due {
            let tenant = TenantId(id);
            match tenant_context::scope(tenant, self.queue_ocr_backfill(default_on)).await {
                Ok(Some(queued)) => info!(%tenant, "OCR backfill: queued {queued} file(s)"),
                Ok(None) => {}
                Err(e) => error!(%tenant, "OCR backfill failed (will retry): {e}"),
            }
        }
    }

    /// Queue the current tenant's files that have no final text yet, and
    /// mark the tenant done, in one transaction. The setting row is locked
    /// first, so an administrator turning OCR off meanwhile waits and then
    /// clears the mark (and finds nothing queued that it did not want).
    /// `None` when OCR turned off between the listing and here.
    ///
    /// Cost: one `INSERT … SELECT` over the tenant's live files, each
    /// checked against the extraction cache by primary key; files whose
    /// text is already final are not queued, the rest are read once.
    async fn queue_ocr_backfill(&self, default_on: bool) -> Result<Option<u64>, sqlx::Error> {
        let mut tx = self.maintenance_pool.begin().await?;
        let stored: Option<(Option<bool>,)> = sqlx::query_as(
            "SELECT enabled FROM storage.tenant_ocr_settings
              WHERE tenant_id = auth.current_tenant_id() FOR UPDATE",
        )
        .fetch_optional(&mut *tx)
        .await?;
        if !stored.and_then(|(e,)| e).unwrap_or(default_on) {
            return Ok(None);
        }
        let queued = sqlx::query(
            "INSERT INTO storage.search_index_dirty (file_id, op, tenant_id)
             SELECT f.id, 'upsert', f.tenant_id FROM storage.files f
              WHERE NOT f.is_trashed
                AND f.size <= $1
                AND NOT EXISTS (
                      SELECT 1 FROM storage.blob_extracted_text b
                       WHERE b.tenant_id = f.tenant_id
                         AND b.blob_hash = f.blob_hash
                         AND (b.status IN ('ok', 'too_large') OR b.extractor = $2))",
        )
        .bind(self.max_extract_file_bytes.min(i64::MAX as u64) as i64)
        .bind(TIKA_EXTRACTOR_VERSION)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query(
            "INSERT INTO storage.tenant_ocr_settings (backfill_queued_at) VALUES (now())
             ON CONFLICT (tenant_id) DO UPDATE SET backfill_queued_at = now()",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(queued))
    }

    /// Whether the circuit breaker lets a Tika call through now.
    fn tika_up(&self) -> bool {
        let mut until = self
            .tika_down_until
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match *until {
            Some(t) if Instant::now() < t => false,
            Some(_) => {
                *until = None;
                true
            }
            None => true,
        }
    }

    /// Trip the breaker. Logged once per pause, not once per file.
    fn tika_failed(&self, reason: &str) {
        let mut until = self
            .tika_down_until
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if until.is_none() {
            warn!(
                "OCR extractor (Tika) unavailable, files that need it are queued again \
                 (next try in {} s): {reason}",
                TIKA_DOWN_PAUSE.as_secs()
            );
        }
        *until = Some(Instant::now() + TIKA_DOWN_PAUSE);
    }

    /// Drain and process one queue batch of `tenant`'s. Runs inside that
    /// tenant's scope: row-level security confines every statement to its
    /// rows, and the blob reads to its namespace. Returns the number of
    /// queue rows consumed (0 = nothing due).
    async fn drain_once(&self, tenant: TenantId) -> Result<usize, DrainError> {
        let tenant_id = tenant.to_string();
        let rows: Vec<(i64, Uuid, String, Option<i32>)> = sqlx::query_as(
            "SELECT id, file_id, op, attempts FROM storage.search_index_dirty
              WHERE not_before IS NULL OR not_before <= now()
              ORDER BY id LIMIT $1",
        )
        .bind(DRAIN_BATCH)
        .fetch_all(self.maintenance_pool.as_ref())
        .await?;

        if rows.is_empty() {
            return Ok(0);
        }

        // Latest op per file wins (rows are id-ordered); the queue order of
        // a file is its first row; its retry count the highest of its rows.
        let mut latest_op: HashMap<Uuid, bool> = HashMap::with_capacity(rows.len());
        let mut first_row: HashMap<Uuid, i64> = HashMap::with_capacity(rows.len());
        let mut attempts_of: HashMap<Uuid, i32> = HashMap::new();
        for (id, file_id, op, attempts) in &rows {
            latest_op.insert(*file_id, op == "upsert");
            first_row.entry(*file_id).or_insert(*id);
            let a = attempts.unwrap_or(0);
            attempts_of
                .entry(*file_id)
                .and_modify(|m| *m = (*m).max(a))
                .or_insert(a);
        }
        let upsert_candidates: Vec<Uuid> = latest_op
            .iter()
            .filter_map(|(id, &upsert)| upsert.then_some(*id))
            .collect();
        let mut deletes: HashSet<Uuid> = latest_op
            .iter()
            .filter_map(|(id, &upsert)| (!upsert).then_some(*id))
            .collect();

        // Authoritative state re-read: a queued 'upsert' whose row vanished
        // or got trashed in the meantime becomes a delete.
        //
        // Post-D7: `fi.user_id` is dropped — no longer projected. The
        // Tantivy `user_id` field survives as defence-in-depth but now
        // always indexes `""`. Every query is Must-scoped by `drive_id`.
        // (file_id, drive_id, name, blob_hash, mime, size).
        type FileIndexRow = (Uuid, String, String, String, String, i64);
        let mut files: Vec<FileIndexRow> = if upsert_candidates.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(
                "SELECT fi.id, fi.drive_id::text, fi.name,
                        fi.blob_hash, fi.mime_type, fi.size
                   FROM storage.files fi
                  WHERE fi.id = ANY($1) AND NOT fi.is_trashed",
            )
            .bind(&upsert_candidates)
            .fetch_all(self.maintenance_pool.as_ref())
            .await?
        };
        let found: HashSet<Uuid> = files.iter().map(|f| f.0).collect();
        deletes.extend(upsert_candidates.iter().filter(|id| !found.contains(id)));
        // Queue order, so that a batch cut short by its OCR budget leaves
        // the newest rows, not random ones, for the next pass.
        files.sort_by_key(|f| first_row.get(&f.0).copied().unwrap_or(i64::MAX));

        // The tenant's OCR switch, read in its scope. Unreadable = the
        // whole batch waits: indexing images as "nothing to read" would
        // leave them without text for good.
        let ocr_on = match &self.ocr {
            Some(ocr) => ocr.setting.effective().await?,
            None => false,
        };

        // `supports` lowercases the MIME (and, on a generic MIME, the extension)
        // — 1–2 allocations per call. Classify each file ONCE here and thread the
        // flags through both the wanted-hashes filter and the per-file records
        // loop below, where they used to be re-derived a second time per file.
        let kinds: Vec<(bool, bool)> = files
            .iter()
            .map(|(_, _, name, _, mime, _)| {
                (
                    text_extractor::supports(name, mime),
                    ocr_on && document_format::ocr_candidate(name, mime),
                )
            })
            .collect();

        // Per-blob text: batch-read the extraction cache, extract misses.
        let wanted_hashes: Vec<String> = files
            .iter()
            .zip(&kinds)
            .filter(|&(f, &(basic, ocr))| {
                (basic || ocr) && f.5 as u64 <= self.max_extract_file_bytes
            })
            .map(|(f, _)| f.3.clone())
            .collect();
        let mut cached: HashMap<String, CachedText> = HashMap::new();
        if !wanted_hashes.is_empty() {
            let rows: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
                "SELECT blob_hash, text, status, extractor FROM storage.blob_extracted_text
                  WHERE blob_hash = ANY($1)",
            )
            .bind(&wanted_hashes)
            .fetch_all(self.maintenance_pool.as_ref())
            .await?;
            for (hash, text, status, extractor) in rows {
                cached.insert(
                    hash,
                    CachedText {
                        text,
                        status,
                        extractor,
                    },
                );
            }
        }

        let mut resolved_by_hash: HashMap<String, Resolved> = HashMap::new();
        let mut ocr_calls = 0usize;
        // Files whose rows stay queued: the batch's OCR budget ran out
        // before them.
        let mut left_for_later: HashSet<Uuid> = HashSet::new();
        // Files to queue again with a backoff: Tika was down.
        let mut retry: Vec<(Uuid, i32)> = Vec::new();
        let mut records = Vec::with_capacity(files.len());
        for ((file_id, drive_id, name, blob_hash, mime, size), (basic, ocr)) in
            files.into_iter().zip(kinds)
        {
            if !left_for_later.is_empty() {
                left_for_later.insert(file_id);
                continue;
            }
            let resolved = match resolved_by_hash.get(&blob_hash) {
                Some(done) => done.clone(),
                None => {
                    let too_large = size as u64 > self.max_extract_file_bytes;
                    let plan = plan_for(basic, ocr, too_large, cached.get(&blob_hash));
                    let needs_ocr = matches!(plan, Plan::Ocr | Plan::BasicThenOcr);
                    if needs_ocr && ocr_calls >= MAX_OCR_PER_BATCH {
                        left_for_later.insert(file_id);
                        continue;
                    }
                    let done = self
                        .resolve(plan, &blob_hash, &name, &mime, &mut ocr_calls)
                        .await;
                    resolved_by_hash.insert(blob_hash.clone(), done.clone());
                    done
                }
            };
            let content = match resolved {
                Resolved::Content(content) => content,
                Resolved::RetryLater => {
                    retry.push((file_id, attempts_of.get(&file_id).copied().unwrap_or(0)));
                    None
                }
            };

            let preview = content
                .as_deref()
                .map(|t| truncate_on_char(t, PREVIEW_BYTES));
            records.push(IndexDocRecord {
                file_id: file_id.to_string(),
                tenant_id: tenant_id.clone(),
                user_id: String::new(),
                drive_id,
                name,
                content,
                preview,
            });
        }

        // One batched Tantivy commit, off the async runtime.
        let index = self.index.clone();
        let delete_ids: Vec<String> = deletes.iter().map(Uuid::to_string).collect();
        let applied: Result<(), String> =
            match tokio::task::spawn_blocking(move || index.apply_batch(records, delete_ids)).await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(format!("join: {e}")),
            };
        if let Err(e) = applied {
            // Queue rows survive — the next tick retries the whole batch.
            error!("Tantivy batch apply failed (will retry): {e}");
            return Ok(0);
        }

        // Only now is the work durable in the index — drop the consumed
        // queue rows, and queue the files Tika could not read yet, in one
        // transaction: a crash between the two must not lose the retry.
        let consumed: Vec<i64> = rows
            .iter()
            .filter(|(_, file_id, _, _)| !left_for_later.contains(file_id))
            .map(|r| r.0)
            .collect();
        let mut tx = self.maintenance_pool.begin().await?;
        sqlx::query("DELETE FROM storage.search_index_dirty WHERE id = ANY($1)")
            .bind(&consumed)
            .execute(&mut *tx)
            .await?;
        if !retry.is_empty() {
            let (ids, attempts): (Vec<Uuid>, Vec<i32>) = retry.into_iter().unzip();
            let delays: Vec<i64> = attempts.iter().map(|a| retry_delay_secs(*a)).collect();
            let next: Vec<i32> = attempts.iter().map(|a| a.saturating_add(1)).collect();
            sqlx::query(
                "INSERT INTO storage.search_index_dirty (file_id, op, tenant_id, not_before, attempts)
                 SELECT r.file_id, 'upsert', $4::uuid,
                        now() + make_interval(secs => r.delay), r.attempts
                   FROM unnest($1::uuid[], $2::bigint[], $3::int[]) AS r(file_id, delay, attempts)",
            )
            .bind(&ids)
            .bind(&delays)
            .bind(&next)
            .bind(tenant.0)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;

        Ok(consumed.len())
    }

    /// Carry out one file's plan. `ocr_calls` counts the batch's Tika calls.
    async fn resolve(
        &self,
        plan: Plan,
        blob_hash: &str,
        name: &str,
        mime: &str,
        ocr_calls: &mut usize,
    ) -> Resolved {
        match plan {
            Plan::Skip => Resolved::Content(None),
            Plan::Cached(content) => Resolved::Content(content),
            Plan::TooLarge => {
                self.store_extraction(blob_hash, None, "too_large", EXTRACTOR_VERSION)
                    .await;
                Resolved::Content(None)
            }
            Plan::Basic => match self.extract_basic(blob_hash, name, mime).await {
                BasicResult::Text(text) => Resolved::Content(Some(text)),
                BasicResult::NoText | BasicResult::NotRead => Resolved::Content(None),
            },
            Plan::BasicThenOcr => match self.extract_basic(blob_hash, name, mime).await {
                BasicResult::Text(text) => Resolved::Content(Some(text)),
                BasicResult::NoText => {
                    *ocr_calls += 1;
                    self.extract_ocr(blob_hash).await
                }
                BasicResult::NotRead => Resolved::Content(None),
            },
            Plan::Ocr => {
                *ocr_calls += 1;
                self.extract_ocr(blob_hash).await
            }
        }
    }

    /// Read the blob (the caller checked its size), run the built-in
    /// extractor on the blocking pool, and persist the terminal outcome
    /// keyed by blob hash. Transient read failures persist nothing — the
    /// next queue event retries.
    async fn extract_basic(&self, blob_hash: &str, name: &str, mime: &str) -> BasicResult {
        let bytes = match self.dedup.read_blob_bytes(blob_hash).await {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!(
                    "Content-index blob read failed for {blob_hash} (will retry on next event): {e}"
                );
                return BasicResult::NotRead;
            }
        };

        let (name, mime, max_text) = (name.to_owned(), mime.to_owned(), self.max_text_bytes);
        let outcome = tokio::task::spawn_blocking(move || {
            text_extractor::extract(&name, &mime, &bytes, max_text)
        })
        .await
        .unwrap_or_else(|e| ExtractedText::Failed(format!("join: {e}")));

        match outcome {
            ExtractedText::Text(text) => {
                self.store_extraction(blob_hash, Some(&text), "ok", EXTRACTOR_VERSION)
                    .await;
                BasicResult::Text(text)
            }
            ExtractedText::Empty => {
                self.store_extraction(blob_hash, None, "empty", EXTRACTOR_VERSION)
                    .await;
                BasicResult::NoText
            }
            ExtractedText::Failed(reason) => {
                warn!("Text extraction failed for blob {blob_hash}: {reason}");
                self.store_extraction(blob_hash, None, "failed", EXTRACTOR_VERSION)
                    .await;
                BasicResult::NoText
            }
            ExtractedText::Unsupported => BasicResult::NotRead,
        }
    }

    /// Send the blob to Tika and persist its verdict under the Tika
    /// extractor version. Tika away: nothing persisted, file retried.
    async fn extract_ocr(&self, blob_hash: &str) -> Resolved {
        let Some(ocr) = &self.ocr else {
            return Resolved::Content(None);
        };
        if !self.tika_up() {
            return Resolved::RetryLater;
        }
        let bytes = match self.dedup.read_blob_bytes(blob_hash).await {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!(
                    "Content-index blob read failed for {blob_hash} (will retry on next event): {e}"
                );
                return Resolved::Content(None);
            }
        };
        match ocr.tika.extract(bytes, self.max_text_bytes).await {
            TikaOutcome::Text(text) => {
                self.store_extraction(blob_hash, Some(&text), "ok", TIKA_EXTRACTOR_VERSION)
                    .await;
                Resolved::Content(Some(text))
            }
            TikaOutcome::Empty => {
                self.store_extraction(blob_hash, None, "empty", TIKA_EXTRACTOR_VERSION)
                    .await;
                Resolved::Content(None)
            }
            TikaOutcome::Failed(reason) => {
                warn!("OCR extraction failed for blob {blob_hash}: {reason}");
                self.store_extraction(blob_hash, None, "failed", TIKA_EXTRACTOR_VERSION)
                    .await;
                Resolved::Content(None)
            }
            TikaOutcome::TooLarge => {
                self.store_extraction(blob_hash, None, "too_large", TIKA_EXTRACTOR_VERSION)
                    .await;
                Resolved::Content(None)
            }
            TikaOutcome::Unavailable(reason) => {
                self.tika_failed(&reason);
                Resolved::RetryLater
            }
        }
    }

    /// Persist an extraction outcome. A Tika verdict replaces the built-in
    /// extractor's "no text"/"failed" for the same blob (that is what OCR
    /// was asked for); nothing ever replaces text already found.
    async fn store_extraction(
        &self,
        blob_hash: &str,
        text: Option<&str>,
        status: &str,
        extractor: &str,
    ) {
        if let Err(e) = sqlx::query(
            "INSERT INTO storage.blob_extracted_text (blob_hash, text, status, extractor)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (tenant_id, blob_hash) DO UPDATE SET
                    text = EXCLUDED.text,
                    status = EXCLUDED.status,
                    extractor = EXCLUDED.extractor,
                    extracted_at = now()
              WHERE EXCLUDED.extractor = $5
                AND storage.blob_extracted_text.status NOT IN ('ok', 'too_large')
                AND storage.blob_extracted_text.extractor <> $5",
        )
        .bind(blob_hash)
        .bind(text)
        .bind(status)
        .bind(extractor)
        .bind(TIKA_EXTRACTOR_VERSION)
        .execute(self.maintenance_pool.as_ref())
        .await
        {
            warn!("Failed to cache extraction for blob {blob_hash}: {e}");
        }
    }

    /// Drop extraction rows whose blob no longer backs any live file of
    /// the same tenant. Uses the `idx_files_blob_hash` index; runs hourly on
    /// the maintenance pool, in platform scope (pure SQL over every
    /// tenant's rows). The tenant match matters: the same bytes in another
    /// tenant are that tenant's blob, and must not keep this row alive.
    async fn sweep_orphaned_text(&self) {
        let sweep = sqlx::query(
            "DELETE FROM storage.blob_extracted_text bet
              WHERE NOT EXISTS (SELECT 1 FROM storage.files f
                                 WHERE f.blob_hash = bet.blob_hash
                                   AND f.tenant_id = bet.tenant_id)",
        )
        .execute(self.maintenance_pool.as_ref());
        match tenant_context::platform_scope(sweep).await {
            Ok(result) if result.rows_affected() > 0 => {
                debug!(
                    "Content-index sweep: dropped {} orphaned extraction row(s)",
                    result.rows_affected()
                );
            }
            Ok(_) => {}
            Err(e) => error!("Content-index orphan sweep failed: {e}"),
        }
    }
}

/// Truncate on a char boundary at most `max_bytes` into `s`.
fn truncate_on_char(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::{
        CachedText, EXTRACTOR_VERSION, Plan, TIKA_EXTRACTOR_VERSION, plan_for, retry_delay_secs,
        truncate_on_char,
    };

    fn row(status: &str, extractor: &str, text: Option<&str>) -> CachedText {
        CachedText {
            text: text.map(str::to_owned),
            status: status.to_owned(),
            extractor: extractor.to_owned(),
        }
    }

    /// Nothing changes for a tenant without OCR: the built-in extractor
    /// and its cache decide exactly as before phase B.
    #[test]
    fn without_ocr_the_built_in_extractor_decides_alone() {
        assert_eq!(plan_for(true, false, false, None), Plan::Basic);
        assert_eq!(plan_for(false, false, false, None), Plan::Skip);
        assert_eq!(plan_for(true, false, true, None), Plan::TooLarge);
        let empty = row("empty", EXTRACTOR_VERSION, None);
        assert_eq!(
            plan_for(true, false, false, Some(&empty)),
            Plan::Cached(None)
        );
        let ok = row("ok", EXTRACTOR_VERSION, Some("text"));
        assert_eq!(
            plan_for(true, false, false, Some(&ok)),
            Plan::Cached(Some("text".into()))
        );
    }

    /// With OCR on: pictures go to Tika alone, documents only after the
    /// built-in extractor found nothing (a scanned PDF reads as empty).
    #[test]
    fn with_ocr_tika_reads_what_the_built_in_extractor_cannot() {
        // An image: the built-in extractor has no reader for it.
        assert_eq!(plan_for(false, true, false, None), Plan::Ocr);
        // A PDF never seen: built-in first, Tika if it finds nothing.
        assert_eq!(plan_for(true, true, false, None), Plan::BasicThenOcr);
        // A PDF the built-in extractor already found empty or failed on.
        for status in ["empty", "failed"] {
            let basic = row(status, EXTRACTOR_VERSION, None);
            assert_eq!(plan_for(true, true, false, Some(&basic)), Plan::Ocr);
        }
        // Text already found is never sent to Tika.
        let ok = row("ok", EXTRACTOR_VERSION, Some("layer"));
        assert_eq!(
            plan_for(true, true, false, Some(&ok)),
            Plan::Cached(Some("layer".into()))
        );
        // Over the size limit: nothing is sent anywhere.
        assert_eq!(plan_for(false, true, true, None), Plan::TooLarge);
        let big = row("too_large", EXTRACTOR_VERSION, None);
        assert_eq!(plan_for(true, true, false, Some(&big)), Plan::Cached(None));
    }

    /// Tika's own verdict is final for its version: its "no text" on a
    /// blank page must not send the file back to Tika on every event.
    #[test]
    fn a_tika_verdict_is_final_and_kept_after_ocr_is_turned_off() {
        for status in ["empty", "failed"] {
            let tika = row(status, TIKA_EXTRACTOR_VERSION, None);
            assert_eq!(
                plan_for(false, true, false, Some(&tika)),
                Plan::Cached(None)
            );
        }
        // OCR turned off later: text Tika found stays searchable.
        let tika_ok = row("ok", TIKA_EXTRACTOR_VERSION, Some("ocr text"));
        assert_eq!(
            plan_for(true, false, false, Some(&tika_ok)),
            Plan::Cached(Some("ocr text".into()))
        );
    }

    #[test]
    fn retries_back_off_from_five_seconds_to_an_hour() {
        assert_eq!(retry_delay_secs(0), 5);
        assert_eq!(retry_delay_secs(1), 10);
        assert_eq!(retry_delay_secs(5), 160);
        assert_eq!(retry_delay_secs(10), 3600);
        assert_eq!(retry_delay_secs(1000), 3600);
        assert_eq!(retry_delay_secs(-3), 5);
    }

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate_on_char("patatas", 4), "pata");
        // 'ñ' is 2 bytes — a cut landing inside it must back off ("ñoño" is
        // ñ:0-1 o:2 ñ:3-4 o:5, so a 4-byte cut falls mid-ñ and yields "ño").
        assert_eq!(truncate_on_char("ñoño", 4), "ño");
        assert_eq!(truncate_on_char("ok", 10), "ok");
    }
}
