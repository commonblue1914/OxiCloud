//! Wire shape of a file version (`GET /api/files/{id}/versions`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::application::ports::file_version_ports::FileVersion;

/// One stored version of a file's content, newest first in a listing.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FileVersionDto {
    /// Version id — names the version only together with its file id.
    pub id: String,
    /// The file this is a version of.
    pub file_id: String,
    /// Size of this version's content in bytes.
    pub size: u64,
    pub mime_type: String,
    /// BLAKE3 of this version's content (same key as `FileDto.content_hash`).
    pub content_hash: String,
    /// When this content was written (its content clock while current, RFC 3339 UTC).
    pub modified_at: DateTime<Utc>,
    /// Who wrote this content, when known.
    pub modified_by: Option<String>,
    /// When a later write replaced it (server clock, RFC 3339 UTC).
    pub superseded_at: DateTime<Utc>,
    /// Whose write replaced it, when known.
    pub superseded_by: Option<String>,
}

impl From<FileVersion> for FileVersionDto {
    fn from(v: FileVersion) -> Self {
        Self {
            id: v.id.to_string(),
            file_id: v.file_id.to_string(),
            size: v.size,
            mime_type: v.mime_type,
            content_hash: v.blob_hash,
            modified_at: v.content_modified_at,
            modified_by: v.content_modified_by.map(|u| u.to_string()),
            superseded_at: v.superseded_at,
            superseded_by: v.superseded_by.map(|u| u.to_string()),
        }
    }
}
