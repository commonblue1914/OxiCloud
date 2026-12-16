//! `resumable_uploads_expiry` — remove resumable uploads past their
//! expiry, and upload directories that no row accounts for.
//!
//! Runs once per tenant (the scheduler scopes each run), so the rows it
//! sees and the directory it lists are that tenant's alone.
//!
//! ## Order: bytes first, then the row
//!
//! The row is what makes an upload findable. Deleting it first and then
//! failing to unlink would leave bytes nothing points at. So the part
//! directory goes first, and the row only once it is gone. An expired
//! upload cannot come back to life in between (`append_part` refuses an
//! expired row), so there is no write to race.
//!
//! ## It pauses; it does not skip
//!
//! When a directory cannot be removed the row is KEPT and the run goes on
//! to the other uploads, but it does not end as a success: it returns
//! [`RunOutcome::PausedRetryable`] with the cursor just before the first
//! upload it could not clean, and the reason `partial_bytes_unlink_failed`.
//! The run then shows as paused with that reason, and resuming picks up
//! at that upload. (`AGENTS.md` § Resilience: a job that skips work must
//! never report success.)
//!
//! ## Orphan directories
//!
//! A directory under the tenant's upload root with no row belongs to an
//! upload whose row is gone (terminated or expired while a request was
//! still writing a part). They are removed once older than
//! [`ORPHAN_GRACE`]. A directory is only ever created after its row, so a
//! directory without a row is never an upload about to exist.
//!
//! ## NextCloud chunk sessions
//!
//! The other kind of unfinished upload is a directory and nothing else:
//! there is no row to expire. One nobody has written to for a day goes in
//! the same run (`NextcloudChunkedUploadService::remove_idle_sessions`).
//!
//! Design: `docs/architecture/resumable-uploads.md`.

use async_trait::async_trait;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

use crate::application::services::resumable_upload_service::COMPLETION_STALE_SECS;
use crate::infrastructure::repositories::pg::resumable_upload_pg_repository::ResumableUploadPgRepository;
use crate::infrastructure::scheduler::{
    JobRegistry, JobRunArgs, JobStore, JobStoreProvider, Mutates, RecoverableJobHandler,
    RunOutcome, RunStatus,
};
use crate::infrastructure::services::nextcloud_chunked_upload_service::{
    NextcloudChunkedUploadService, SESSION_IDLE_LIMIT,
};
use crate::infrastructure::services::resumable_upload_parts::ResumablePartStore;

pub const RESUMABLE_UPLOADS_EXPIRY_JOB_NAME: &str = "resumable_uploads_expiry";

/// How often the sweep runs. Expiry is enforced by the row the moment it
/// passes (an expired upload answers 410); the job only frees the disk.
pub const RESUMABLE_UPLOADS_EXPIRY_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Age below which a directory without a row is left alone.
pub const ORPHAN_GRACE: Duration = Duration::from_secs(3600);

/// The stable `error_reason` of a paused run.
pub const UNLINK_FAILED_REASON: &str = "partial_bytes_unlink_failed";

const PAGE: i64 = 200;

/// What one sweep did.
#[derive(Debug, Default, Clone)]
pub struct SweepReport {
    /// Expired uploads removed (bytes and row).
    pub expired_removed: u64,
    /// Row-less directories removed.
    pub orphans_removed: u64,
    /// Abandoned NextCloud chunk sessions removed.
    pub chunk_sessions_removed: u64,
    /// Uploads or directories whose bytes could not be removed.
    pub failed: u64,
    /// The last upload id before the first failure: where a resumed run
    /// starts (exclusive). `None` with `failed > 0` = from the beginning.
    pub resume_after: Option<Uuid>,
    /// First failure, for the operator.
    pub first_error: Option<String>,
    /// An operator asked the run to stop here.
    pub stopped_at: Option<Option<Uuid>>,
}

pub struct ResumableUploadsExpiry {
    repo: Arc<ResumableUploadPgRepository>,
    parts: Arc<ResumablePartStore>,
    chunk_sessions: Option<Arc<NextcloudChunkedUploadService>>,
    orphan_grace: Duration,
}

impl ResumableUploadsExpiry {
    pub fn new(repo: Arc<ResumableUploadPgRepository>, parts: Arc<ResumablePartStore>) -> Self {
        Self {
            repo,
            parts,
            chunk_sessions: None,
            orphan_grace: ORPHAN_GRACE,
        }
    }

    /// Also remove abandoned NextCloud chunk sessions.
    pub fn with_chunk_sessions(mut self, sessions: Arc<NextcloudChunkedUploadService>) -> Self {
        self.chunk_sessions = Some(sessions);
        self
    }

    /// Tests only: judge orphans by another age.
    pub fn with_orphan_grace(mut self, grace: Duration) -> Self {
        self.orphan_grace = grace;
        self
    }

    pub async fn register_recoverable_job(
        self: Arc<Self>,
        registry: &JobRegistry,
        provider: &Arc<dyn JobStoreProvider>,
        interval: Option<Duration>,
    ) -> Arc<Self> {
        registry
            .register_recoverable_job(self.clone(), provider.clone(), interval)
            .await;
        self
    }

    /// One pass over the calling tenant, from `after` (exclusive).
    /// `store` is polled for a stop request and checkpointed when given.
    pub async fn sweep(
        &self,
        after: Option<Uuid>,
        store: Option<&dyn JobStore>,
    ) -> Result<SweepReport, String> {
        let mut report = SweepReport::default();
        let mut cursor = after;
        loop {
            if let Some(store) = store {
                match store.status().await {
                    Ok(RunStatus::CancelRequested) => {
                        report.stopped_at = Some(cursor);
                        return Ok(report);
                    }
                    Ok(_) => {}
                    Err(e) => return Err(format!("status poll: {e}")),
                }
            }
            let page = self
                .repo
                .expired_page(cursor, PAGE, COMPLETION_STALE_SECS)
                .await
                .map_err(|e| format!("list expired uploads: {e}"))?;
            let Some(last) = page.last().copied() else {
                break;
            };
            let mut settled = 0u64;
            for id in page {
                match self.parts.remove_upload(id).await {
                    Ok(()) => match self.repo.delete_expired(id).await {
                        Ok(true) => {
                            report.expired_removed += 1;
                            tracing::info!(
                                target: "audit",
                                event = "tus.upload_expired",
                                reason = "past_expiry",
                                upload_id = %id,
                                "🧽 expired resumable upload removed",
                            );
                        }
                        Ok(false) => {}
                        Err(e) => return Err(format!("delete expired upload {id}: {e}")),
                    },
                    Err(e) => {
                        tracing::error!(
                            target: "audit",
                            event = "tus.upload_expiry_failed",
                            reason = UNLINK_FAILED_REASON,
                            upload_id = %id,
                            "👮🏻‍♂️ could not remove the bytes of an expired upload; its row is kept: {e}",
                        );
                        if report.failed == 0 {
                            report.resume_after = cursor;
                            report.first_error = Some(format!("upload {id}: {e}"));
                        }
                        report.failed += 1;
                    }
                }
                settled += 1;
                cursor = Some(id);
            }
            cursor = Some(last);
            // Checkpoint only while nothing has failed: after a failure
            // the resume point is the one before it, not the latest.
            if let Some(store) = store
                && report.failed == 0
                && let Err(e) = store.checkpoint(last.as_bytes().to_vec(), settled).await
            {
                return Err(format!("checkpoint: {e}"));
            }
        }
        self.sweep_orphans(&mut report).await?;
        if let Some(sessions) = &self.chunk_sessions {
            let idle = sessions
                .remove_idle_sessions(SESSION_IDLE_LIMIT)
                .await
                .map_err(|e| format!("list chunk sessions: {e}"))?;
            report.chunk_sessions_removed = idle.removed;
            report.failed += idle.failed;
            report.first_error = report.first_error.or(idle.first_error);
        }
        Ok(report)
    }

    async fn sweep_orphans(&self, report: &mut SweepReport) -> Result<(), String> {
        let dirs = self
            .parts
            .upload_dirs()
            .await
            .map_err(|e| format!("list upload directories: {e}"))?;
        let now = SystemTime::now();
        let old: Vec<Uuid> = dirs
            .into_iter()
            .filter(|(_, mtime)| {
                // No mtime = cannot judge its age = leave it.
                mtime
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age >= self.orphan_grace)
            })
            .map(|(id, _)| id)
            .collect();
        for chunk in old.chunks(500) {
            let with_row = self
                .repo
                .existing(chunk)
                .await
                .map_err(|e| format!("look up upload rows: {e}"))?;
            for id in chunk.iter().filter(|id| !with_row.contains(id)) {
                match self.parts.remove_upload(*id).await {
                    Ok(()) => {
                        report.orphans_removed += 1;
                        tracing::info!(
                            target: "audit",
                            event = "tus.orphan_bytes_removed",
                            reason = "no_upload_row",
                            upload_id = %id,
                            "🧽 removed upload bytes that no upload accounts for",
                        );
                    }
                    Err(e) => {
                        tracing::error!(
                            target: "audit",
                            event = "tus.upload_expiry_failed",
                            reason = UNLINK_FAILED_REASON,
                            upload_id = %id,
                            "👮🏻‍♂️ could not remove upload bytes that no upload accounts for: {e}",
                        );
                        if report.first_error.is_none() {
                            report.first_error = Some(format!("orphan directory {id}: {e}"));
                        }
                        report.failed += 1;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn outcome(report: SweepReport) -> RunOutcome {
        let cursor = |id: Option<Uuid>| id.map(|u| u.as_bytes().to_vec()).unwrap_or_default();
        if let Some(at) = report.stopped_at {
            return RunOutcome::Paused { cursor: cursor(at) };
        }
        if report.failed > 0 {
            return RunOutcome::PausedRetryable {
                cursor: cursor(report.resume_after),
                reason: UNLINK_FAILED_REASON.to_string(),
                detail: format!(
                    "{} upload(s) could not be cleaned up and were kept ({} removed). First: {}",
                    report.failed,
                    report.expired_removed + report.orphans_removed + report.chunk_sessions_removed,
                    report.first_error.unwrap_or_default(),
                ),
            };
        }
        RunOutcome::completed_with(serde_json::json!({
            "expired_removed": report.expired_removed,
            "orphans_removed": report.orphans_removed,
            "chunk_sessions_removed": report.chunk_sessions_removed,
        }))
    }
}

#[async_trait]
impl RecoverableJobHandler for ResumableUploadsExpiry {
    fn name(&self) -> &str {
        RESUMABLE_UPLOADS_EXPIRY_JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Removes resumable (tus) uploads that passed their expiry without being \
         finished, together with their partially uploaded bytes, upload \
         directories that no upload accounts for, and Nextcloud chunked uploads \
         nobody has continued for a day. Nothing a user has stored is \
         touched: an unfinished upload is not a file yet. If some bytes cannot be \
         removed the upload is kept and the run pauses with the reason \
         `partial_bytes_unlink_failed` instead of reporting success."
    }

    fn mutates(&self) -> Mutates {
        // Removing expired scratch IS the job; there is nothing to repair
        // and nothing a user stored to lose.
        Mutates::Always
    }

    fn repair_description(&self) -> Option<&'static str> {
        None
    }

    async fn run_resumable(
        &self,
        store: &dyn JobStore,
        _args: &JobRunArgs,
        resume_cursor: Option<Vec<u8>>,
    ) -> RunOutcome {
        let after = resume_cursor
            .as_deref()
            .and_then(|b| Uuid::from_slice(b).ok());
        match self.sweep(after, Some(store)).await {
            Ok(report) => Self::outcome(report),
            Err(message) => RunOutcome::Failed { message },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sweep_that_left_bytes_behind_is_a_pause_not_a_success() {
        let stuck = Uuid::new_v4();
        let before = Uuid::new_v4();
        let out = ResumableUploadsExpiry::outcome(SweepReport {
            expired_removed: 3,
            failed: 1,
            resume_after: Some(before),
            first_error: Some(format!("upload {stuck}: denied")),
            ..Default::default()
        });
        match out {
            RunOutcome::PausedRetryable {
                cursor,
                reason,
                detail,
            } => {
                assert_eq!(cursor, before.as_bytes().to_vec());
                assert_eq!(reason, UNLINK_FAILED_REASON);
                assert!(detail.contains(&stuck.to_string()));
            }
            other => panic!("expected a retryable pause, got {other:?}"),
        }
    }

    #[test]
    fn a_clean_sweep_completes() {
        let out = ResumableUploadsExpiry::outcome(SweepReport {
            expired_removed: 2,
            ..Default::default()
        });
        assert!(matches!(out, RunOutcome::Completed { .. }));
    }
}
