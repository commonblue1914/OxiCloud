//! Resumable uploads (tus 1.0.0): the types shared by the service, the
//! PostgreSQL store and the HTTP door.
//!
//! Design: `docs/architecture/resumable-uploads.md`.

use std::path::PathBuf;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::common::errors::DomainError;
use crate::domain::services::name_conflict::ConflictPolicy;

/// What to do when an update's precondition (the content hash the client
/// started from) no longer holds: the file changed underneath it.
///
/// The default refuses (412). Nothing is ever overwritten silently; the
/// only other choice keeps both contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StalePolicy {
    /// 412 Precondition Failed. The file is untouched.
    #[default]
    Fail,
    /// Store the upload next to the file as
    /// `<name> (conflicted copy <date> <user>).<ext>`.
    ConflictedCopy,
}

impl StalePolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            StalePolicy::Fail => "fail",
            StalePolicy::ConflictedCopy => "conflicted_copy",
        }
    }
}

impl FromStr for StalePolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "fail" => Ok(StalePolicy::Fail),
            "conflicted_copy" | "conflicted-copy" => Ok(StalePolicy::ConflictedCopy),
            other => Err(format!(
                "Invalid stale policy '{other}': expected 'fail' or 'conflicted_copy'"
            )),
        }
    }
}

/// Where a resumable upload lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadTarget {
    /// A new file in this folder.
    Folder(Uuid),
    /// New content for this existing file.
    File(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadState {
    Active,
    Completing,
    Completed,
}

impl UploadState {
    pub fn as_str(self) -> &'static str {
        match self {
            UploadState::Active => "active",
            UploadState::Completing => "completing",
            UploadState::Completed => "completed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(UploadState::Active),
            "completing" => Some(UploadState::Completing),
            "completed" => Some(UploadState::Completed),
            _ => None,
        }
    }
}

/// One row of `storage.resumable_uploads`.
#[derive(Debug, Clone)]
pub struct UploadRecord {
    pub id: Uuid,
    pub user_id: Uuid,
    pub target: UploadTarget,
    pub filename: String,
    pub mime_type: String,
    pub source_modified_at: Option<i64>,
    pub on_conflict: ConflictPolicy,
    pub base_hash: Option<String>,
    pub on_stale: StalePolicy,
    /// The `Upload-Metadata` header as the client sent it.
    pub metadata: String,
    pub length: u64,
    /// Bytes durably stored and recorded. The only offset ever reported.
    pub offset: u64,
    pub parts: Vec<String>,
    pub part_sizes: Vec<u64>,
    pub state: UploadState,
    pub result_file_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Decided by the database clock, so the app's clock cannot disagree
    /// with the conditional UPDATEs that enforce it.
    pub expired: bool,
}

impl UploadRecord {
    pub fn is_fully_received(&self) -> bool {
        self.offset == self.length
    }
}

/// What a client asks for when it creates an upload, after the door has
/// parsed and validated the wire form.
#[derive(Debug, Clone)]
pub struct NewUpload {
    pub target: UploadTarget,
    /// Required for a folder target; ignored for a file target (the file
    /// keeps its name).
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub source_modified_at: Option<i64>,
    pub on_conflict: ConflictPolicy,
    pub base_hash: Option<String>,
    pub on_stale: StalePolicy,
    pub metadata: String,
    pub length: u64,
}

/// A place to stream one PATCH body to. Nothing about it is recorded
/// until [`crate::application::services::resumable_upload_service::ResumableUploadService::commit_append`]
/// succeeds; until then the file is not part of the upload.
#[derive(Debug, Clone)]
pub struct PartSlot {
    pub upload_id: Uuid,
    pub name: String,
    pub path: PathBuf,
    /// The offset this part starts at (the upload's offset when the slot
    /// was handed out).
    pub offset: u64,
    /// Bytes the upload still lacks: the hard cap for this body.
    pub remaining: u64,
}

/// A fully received upload, claimed by one request for completion.
#[derive(Debug, Clone)]
pub struct CompletionTicket {
    pub record: UploadRecord,
    /// Part files in assembly order, each verified to have its recorded
    /// size.
    pub part_paths: Vec<PathBuf>,
    /// `true` when an earlier completion attempt was cut off (the claim
    /// was stale and has been taken over). The file may already exist.
    pub retaken: bool,
    /// When the cut-off attempt had taken its claim (only if `retaken`).
    pub previous_claim_at: Option<DateTime<Utc>>,
    pub claimed_at: DateTime<Utc>,
}

/// How a completed upload was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveKind {
    /// A new file under the requested name.
    Created,
    /// A new file under a disambiguated name (`on_conflict = rename`).
    Renamed,
    /// New content of an existing file; the previous content is a version.
    Updated,
    /// The existing file had changed: stored next to it as a conflicted
    /// copy, the file itself untouched.
    ConflictedCopy,
}

impl SaveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SaveKind::Created => "created",
            SaveKind::Renamed => "renamed",
            SaveKind::Updated => "updated",
            SaveKind::ConflictedCopy => "conflicted_copy",
        }
    }
}

/// Why a resumable-upload operation did not go through. The door maps
/// each to its tus status code.
#[derive(Debug)]
pub enum ResumableError {
    /// Anything the rest of the server already has a status for
    /// (not found, forbidden, quota, validation, conflict, precondition).
    Domain(DomainError),
    /// `Upload-Offset` is not the upload's offset (409). Carries the real
    /// one so the client can resume from it.
    OffsetMismatch { current: u64 },
    /// Declared length above `Tus-Max-Size` (413).
    TooLarge { max: u64 },
    /// The upload is past its expiry (410).
    Expired,
    /// Another request is completing this upload right now (423).
    Completing,
}

impl From<DomainError> for ResumableError {
    fn from(e: DomainError) -> Self {
        ResumableError::Domain(e)
    }
}

/// Limits of the resumable-upload surface (`OXICLOUD_TUS_*`).
#[derive(Debug, Clone, Copy)]
pub struct ResumableLimits {
    /// Largest upload accepted (`Tus-Max-Size`). 0 = no cap: only the
    /// quotas bound an upload, and `Tus-Max-Size` is not sent.
    pub max_size: u64,
    /// Seconds an upload is kept after its CREATION. The deadline is
    /// fixed; later activity does not move it.
    pub ttl_secs: u64,
    /// Sum of the declared lengths of one user's unfinished uploads.
    /// 0 = no per-user cap.
    pub max_inflight_bytes_per_user: u64,
    /// Same sum over a whole tenant. 0 = no tenant-wide cap.
    pub max_inflight_bytes_per_tenant: u64,
}
