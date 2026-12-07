use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::application::dtos::timestamp_helpers::{
    deserialize_flex_datetime_option, epoch_to_datetime,
};
use crate::domain::entities::share::{DropLimits, Share};

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ShareDto {
    pub id: String,
    pub item_id: String,
    pub item_name: Option<String>,
    pub item_type: String,
    pub token: String,
    pub url: String,
    pub has_password: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Creation timestamp (RFC 3339 UTC).
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub access_count: u64,
    /// `None` = unlimited.
    pub max_downloads: Option<u32>,
    pub download_count: u64,
    /// `read` (view and download) or `upload_only` (a drop: the visitor
    /// may add files to the folder and can see nothing in it).
    pub permission: String,
    /// The limits of an upload-only link. Absent on a `read` link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload: Option<ShareDropDto>,
}

/// Limits of an upload-only link (a drop).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct ShareDropDto {
    /// Largest single file the link accepts, bytes.
    pub max_file_bytes: u64,
    /// Cap on everything received through the link, bytes. `null` = none
    /// of its own; the drive, user and organisation quotas still apply.
    pub max_total_bytes: Option<u64>,
    /// Cap on the number of files received. `null` = none of its own.
    pub max_files: Option<u32>,
    /// Bytes received so far. Shown to the link's owner only: a visitor
    /// learns nothing about what others uploaded, not even how much.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_received: Option<u64>,
    /// Files received so far. Owner only, like `bytes_received`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_received: Option<u32>,
}

impl ShareDropDto {
    fn from_limits(d: &DropLimits) -> Self {
        Self {
            max_file_bytes: d.max_file_bytes,
            max_total_bytes: d.max_total_bytes,
            max_files: d.max_files,
            bytes_received: Some(d.bytes_received),
            files_received: Some(d.files_received),
        }
    }
}

/// What a successful drop upload answers.
///
/// Deliberately nothing about the stored file: not its id, and not its
/// name. A name collision is resolved by renaming, and echoing
/// `report (2).pdf` would tell the visitor that `report.pdf` already
/// exists in a folder they may not look into.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct DropReceiptDto {
    pub received: bool,
    /// Bytes the server stored for this upload.
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateShareDto {
    pub item_id: String,
    pub item_name: Option<String>,
    pub item_type: String,
    pub password: Option<String>,
    /// Inbound request accepts an integer epoch second OR an RFC 3339
    /// string — see `timestamp_helpers::deserialize_flex_datetime_option`.
    /// Outbound serialization is always RFC 3339.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_flex_datetime_option"
    )]
    pub expires_at: Option<DateTime<Utc>>,
    /// Optional cap on content downloads. Omit or `null` for unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_downloads: Option<u32>,
    /// `read` (the default) or `upload_only`. Fixed at creation: a link
    /// never changes kind, so a URL handed out for uploads can never
    /// start serving the folder's content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    /// Upload-only links: largest single file, bytes. Omit for the
    /// server's default (`OXICLOUD_DROP_DEFAULT_MAX_FILE_BYTES`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<u64>,
    /// Upload-only links: cap on everything received, bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<u64>,
    /// Upload-only links: cap on the number of files received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_files: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateShareDto {
    pub password: Option<String>,
    /// See [`CreateShareDto::expires_at`] for the lenient wire contract.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_flex_datetime_option"
    )]
    pub expires_at: Option<DateTime<Utc>>,
    /// Absent leaves the cap alone; `null` removes it; a number sets it.
    // A double `Option` is required: plain `Option<u32>` maps absent and
    // `null` onto the same `None`, making "unlimited" unreachable.
    #[serde(default, deserialize_with = "present_option")]
    pub max_downloads: Option<Option<u32>>,
    /// Upload-only links: new per-file cap, bytes. Absent leaves it alone.
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    /// Upload-only links. Absent leaves it alone; `null` removes the cap.
    #[serde(default, deserialize_with = "present_option")]
    pub max_total_bytes: Option<Option<u64>>,
    /// Upload-only links. Absent leaves it alone; `null` removes the cap.
    #[serde(default, deserialize_with = "present_option")]
    pub max_files: Option<Option<u32>>,
}

fn present_option<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl ShareDto {
    pub fn from_entity(share: &Share, base_url: &str) -> Self {
        let url = format!("{}/s/{}", base_url, share.token());

        Self {
            id: share.id().to_string(),
            item_id: share.item_id().to_string(),
            item_name: share.item_name().map(|s| s.to_string()),
            item_type: share.item_type().to_string(),
            token: share.token().to_string(),
            url,
            has_password: share.has_password(),
            expires_at: share.expires_at().map(epoch_to_datetime),
            created_at: epoch_to_datetime(share.created_at()),
            created_by: share.created_by().to_string(),
            access_count: share.access_count(),
            max_downloads: share.max_downloads(),
            download_count: share.download_count(),
            permission: share.permission().as_str().to_string(),
            upload: share.drop_limits().map(ShareDropDto::from_limits),
        }
    }

    /// The view an anonymous visitor gets: the same link, without what
    /// others did through it. See [`ShareDropDto::bytes_received`].
    pub fn for_visitor(mut self) -> Self {
        if let Some(upload) = self.upload.as_mut() {
            upload.bytes_received = None;
            upload.files_received = None;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::UpdateShareDto;

    #[test]
    fn update_share_dto_keeps_absent_null_and_number_apart() {
        let absent: UpdateShareDto = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.max_downloads, None);

        let cleared: UpdateShareDto = serde_json::from_str(r#"{"max_downloads":null}"#).unwrap();
        assert_eq!(cleared.max_downloads, Some(None));

        let set: UpdateShareDto = serde_json::from_str(r#"{"max_downloads":5}"#).unwrap();
        assert_eq!(set.max_downloads, Some(Some(5)));
    }
}
