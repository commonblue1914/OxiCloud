//! Port for file version history: the immutable records of content a file
//! used to have. See `docs/architecture/file-versions.md`.
//!
//! Versions are WRITTEN by exactly one place — the content swap in
//! `FileBlobWriteRepository::swap_blob_hash`, which every content change
//! (REST, WebDAV, NextCloud, WOPI and editor saves, delta and chunked
//! uploads) goes through. This port only reads them and removes them, and
//! carries no authorization: `FileVersionService` decides who may.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::common::errors::DomainError;

/// Whether content swaps keep the replaced bytes, and how many per file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileVersionPolicy {
    pub enabled: bool,
    /// Versions kept per file, newest first. `0` = no per-file cap (age
    /// retention and quota pruning still apply).
    pub max_per_file: u32,
}

impl FileVersionPolicy {
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            max_per_file: 0,
        }
    }
}

/// One stored version of a file's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
    pub id: Uuid,
    pub file_id: Uuid,
    pub blob_hash: String,
    pub size: u64,
    pub mime_type: String,
    /// The content clock of these bytes while they were current.
    pub content_modified_at: DateTime<Utc>,
    pub content_modified_by: Option<Uuid>,
    /// When a later write replaced them (server clock).
    pub superseded_at: DateTime<Utc>,
    pub superseded_by: Option<Uuid>,
}

/// What one retention pass removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VersionRetentionReport {
    pub expired_by_age: u64,
    pub over_count_cap: u64,
    pub pruned_for_quota_bytes: u64,
    pub bytes_released: u64,
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait FileVersionRepository: Send + Sync + 'static {
    /// Every version of `file_id`, newest first.
    async fn list(&self, file_id: Uuid) -> Result<Vec<FileVersion>, DomainError>;

    /// One version, only if it belongs to `file_id`. A version id paired
    /// with another file's id answers `None`, so authorizing the file is
    /// authorizing the version.
    async fn get(
        &self,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<Option<FileVersion>, DomainError>;

    /// Delete one version (releasing its blob reference) and settle the
    /// drive's counters. `false` when it did not exist for this file.
    async fn delete(&self, file_id: Uuid, version_id: Uuid) -> Result<bool, DomainError>;

    /// Apply the retention rules to every version the current tenant can
    /// see: older than `retention_days` (0 = no age limit), beyond
    /// `max_per_file` per file (0 = no cap), then prune oldest versions in
    /// any drive or personal envelope over its quota.
    async fn apply_retention(
        &self,
        retention_days: u32,
        max_per_file: u32,
    ) -> Result<VersionRetentionReport, DomainError>;
}
