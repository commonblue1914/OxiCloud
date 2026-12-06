//! `file_versions_retention` scheduled job — keeps version history bounded.
//!
//! Each run, for the tenant it runs under (the scheduler runs every job
//! once per active tenant, `scheduler::engine::run_per_tenant`):
//!
//! 1. deletes versions older than the age limit
//!    (`OXICLOUD_FILE_VERSIONS_RETENTION_DAYS`, 0 = no age limit);
//! 2. deletes versions beyond the per-file cap
//!    (`OXICLOUD_FILE_VERSIONS_MAX_PER_FILE`) — the write path enforces the
//!    cap on every save, so this only matters after the cap is lowered;
//! 3. prunes the oldest versions in any drive or personal envelope over
//!    its quota — history only ever occupies free space.
//!
//! Only VERSIONS are ever deleted, never a file or its current content.
//! Each deletion releases the version's blob reference (row trigger); the
//! bytes themselves are reclaimed later by `dedup_gc` → `backend_reclaim`,
//! after their grace period. See `docs/architecture/file-versions.md`.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tracing::info;

use crate::application::ports::file_version_ports::FileVersionRepository;
use crate::infrastructure::scheduler::{
    JobHandler, JobOutcome, JobParam, JobRegistry, JobRunArgs, Mutates,
};

/// Sentinel defaults: "not supplied by the trigger" → use the configured
/// value (same technique as `file_touches_cleanup`).
const DECLARED_DEFAULT: i64 = -1;

static PARAMETERS: [JobParam; 2] = [
    JobParam::number(
        "retention_days",
        DECLARED_DEFAULT,
        "Delete versions superseded more than this many days ago (0 = no age \
         limit, -1 = the configured OXICLOUD_FILE_VERSIONS_RETENTION_DAYS).",
    ),
    JobParam::number(
        "max_per_file",
        DECLARED_DEFAULT,
        "Keep at most this many versions per file (0 = no cap, -1 = the \
         configured OXICLOUD_FILE_VERSIONS_MAX_PER_FILE).",
    ),
];

pub struct FileVersionsRetentionService {
    versions: Arc<dyn FileVersionRepository>,
    retention_days: u32,
    max_per_file: u32,
}

impl FileVersionsRetentionService {
    pub const JOB_NAME: &'static str = "file_versions_retention";

    pub fn new(
        versions: Arc<dyn FileVersionRepository>,
        retention_days: u32,
        max_per_file: u32,
    ) -> Self {
        Self {
            versions,
            retention_days,
            max_per_file,
        }
    }

    /// Hourly: the age rule is a "days" concept, but quota pruning catches
    /// a lowered quota and should not wait a day.
    fn interval() -> Duration {
        Duration::from_secs(3600)
    }

    pub async fn register(self: Arc<Self>, registry: &JobRegistry) -> Arc<Self> {
        registry
            .register(self.clone(), Some(Self::interval()), None)
            .await;
        self
    }

    fn effective(raw: i64, configured: u32) -> u32 {
        if raw < 0 {
            configured
        } else {
            raw.min(u32::MAX as i64) as u32
        }
    }
}

#[async_trait]
impl JobHandler for FileVersionsRetentionService {
    fn name(&self) -> &str {
        Self::JOB_NAME
    }

    fn description(&self) -> &'static str {
        "Deletes file versions older than the retention window or beyond the \
         per-file cap, then prunes the oldest versions in any drive or \
         personal quota that is over its limit. Never deletes a file or its \
         current content."
    }

    fn mutates(&self) -> Mutates {
        Mutates::Always
    }

    fn parameters(&self) -> &'static [JobParam] {
        &PARAMETERS
    }

    async fn run(&self, args: &JobRunArgs) -> JobOutcome {
        let retention_days = Self::effective(
            args.get_number("retention_days", DECLARED_DEFAULT),
            self.retention_days,
        );
        let max_per_file = Self::effective(
            args.get_number("max_per_file", DECLARED_DEFAULT),
            self.max_per_file,
        );
        match self
            .versions
            .apply_retention(retention_days, max_per_file)
            .await
        {
            Ok(r) => {
                let removed = r.expired_by_age + r.over_count_cap;
                info!(
                    target: "audit",
                    event = "file_versions.retention_sweep",
                    retention_days,
                    max_per_file,
                    expired_by_age = r.expired_by_age,
                    over_count_cap = r.over_count_cap,
                    pruned_for_quota_bytes = r.pruned_for_quota_bytes,
                    bytes_released = r.bytes_released,
                    "🗂️ file version retention: {removed} version(s) removed, {} byte(s) released",
                    r.bytes_released,
                );
                JobOutcome::ok_with(
                    removed,
                    serde_json::json!({
                        "retention_days": retention_days,
                        "max_per_file": max_per_file,
                        "expired_by_age": r.expired_by_age,
                        "over_count_cap": r.over_count_cap,
                        "pruned_for_quota_bytes": r.pruned_for_quota_bytes,
                        "bytes_released": r.bytes_released,
                    }),
                )
            }
            Err(e) => JobOutcome::err(format!("file version retention failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_negative_trigger_value_means_the_configured_one() {
        assert_eq!(FileVersionsRetentionService::effective(-1, 30), 30);
        assert_eq!(FileVersionsRetentionService::effective(0, 30), 0);
        assert_eq!(FileVersionsRetentionService::effective(7, 30), 7);
    }
}
