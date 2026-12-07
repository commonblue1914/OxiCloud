use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

// Re-export entity errors from the centralized module
pub use super::entity_errors::ShareError;

#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    id: Uuid,
    item_id: String,
    item_name: Option<String>,
    item_type: ShareItemType,
    token: String,
    password_hash: Option<String>,
    /// Derived from `storage.role_grants.expires_at` — not stored on the share row.
    expires_at: Option<u64>,
    created_at: u64,
    created_by: Uuid,
    access_count: u64,
    /// `None` = unlimited. Enforced when a visitor downloads content
    /// through the link, not when the link is opened.
    max_downloads: Option<u32>,
    download_count: u64,
    /// What a visitor holding the link may do. Not part of `from_raw`:
    /// set with [`Share::with_permission`], `Read` otherwise.
    permission: SharePermission,
    /// Present on an upload-only link read from storage: its limits and
    /// counters. `None` on a read link.
    drop: Option<DropLimits>,
}

/// What a public link lets its visitor do.
///
/// Two levels on purpose. `Read` is view AND download: a visitor who can
/// render a file can save it, so a "view only" level would promise
/// something the server cannot enforce. `UploadOnly` is a drop (a file
/// request): the visitor may add files to the folder and nothing else.
/// It holds no grant, so the visitor credential opens nothing. See
/// `docs/architecture/public-links-and-drops.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SharePermission {
    #[default]
    Read,
    UploadOnly,
}

impl SharePermission {
    pub fn as_str(self) -> &'static str {
        match self {
            SharePermission::Read => "read",
            SharePermission::UploadOnly => "upload_only",
        }
    }

    /// Strict: an unknown value is an error, never a silent `Read`.
    pub fn parse(s: &str) -> Result<Self, ShareError> {
        match s {
            "read" => Ok(SharePermission::Read),
            "upload_only" => Ok(SharePermission::UploadOnly),
            other => Err(ShareError::ValidationError(format!(
                "Invalid permission: {other} (expected read or upload_only)"
            ))),
        }
    }
}

/// Limits and counters of an upload-only link (`storage.share_drops`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropLimits {
    /// Largest single file accepted, bytes.
    pub max_file_bytes: u64,
    /// Cap on everything received through the link; `None` = none of its own.
    pub max_total_bytes: Option<u64>,
    /// Cap on the number of files received; `None` = none of its own.
    pub max_files: Option<u32>,
    pub bytes_received: u64,
    pub files_received: u32,
}

impl DropLimits {
    /// Whether the link's own caps leave room for one more file. The
    /// authoritative check is the reserving UPDATE; this is the early
    /// answer given before any byte is read.
    pub fn has_room(&self) -> bool {
        self.max_files.is_none_or(|m| self.files_received < m)
            && self.max_total_bytes.is_none_or(|m| self.bytes_received < m)
    }

    /// The most one more file may weigh: the per-file cap, narrowed by
    /// what the total cap has left.
    pub fn next_file_cap(&self) -> u64 {
        match self.max_total_bytes {
            Some(total) => self
                .max_file_bytes
                .min(total.saturating_sub(self.bytes_received)),
            None => self.max_file_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ShareItemType {
    File,
    Folder,
}

impl Share {
    pub fn new(
        item_id: String,
        item_name: Option<String>,
        item_type: ShareItemType,
        created_by: Uuid,
        password_hash: Option<String>,
    ) -> Result<Self, ShareError> {
        if item_id.is_empty() {
            return Err(ShareError::ValidationError(
                "Item ID cannot be empty".to_string(),
            ));
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_secs();

        Ok(Self {
            id: Uuid::new_v4(),
            item_id,
            item_name,
            item_type,
            token: Uuid::new_v4().to_string(),
            password_hash,
            expires_at: None,
            created_at: now,
            created_by,
            access_count: 0,
            max_downloads: None,
            download_count: 0,
            permission: SharePermission::Read,
            drop: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_raw(
        id: Uuid,
        item_id: String,
        item_name: Option<String>,
        item_type: ShareItemType,
        token: String,
        password_hash: Option<String>,
        expires_at: Option<u64>,
        created_at: u64,
        created_by: Uuid,
        access_count: u64,
        max_downloads: Option<u32>,
        download_count: u64,
    ) -> Self {
        Self {
            id,
            item_id,
            item_name,
            item_type,
            token,
            password_hash,
            expires_at,
            created_at,
            created_by,
            access_count,
            max_downloads,
            download_count,
            permission: SharePermission::Read,
            drop: None,
        }
    }

    // ── Getters ──

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub fn item_id(&self) -> &str {
        &self.item_id
    }

    pub fn item_name(&self) -> Option<&str> {
        self.item_name.as_deref()
    }

    pub fn item_type(&self) -> &ShareItemType {
        &self.item_type
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn expires_at(&self) -> Option<u64> {
        self.expires_at
    }

    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    pub fn created_by(&self) -> Uuid {
        self.created_by
    }

    pub fn access_count(&self) -> u64 {
        self.access_count
    }

    pub fn max_downloads(&self) -> Option<u32> {
        self.max_downloads
    }

    pub fn download_count(&self) -> u64 {
        self.download_count
    }

    pub fn permission(&self) -> SharePermission {
        self.permission
    }

    pub fn is_drop(&self) -> bool {
        self.permission == SharePermission::UploadOnly
    }

    pub fn drop_limits(&self) -> Option<&DropLimits> {
        self.drop.as_ref()
    }

    // ── Builder-style modifiers (immutable) ──

    pub fn with_max_downloads(mut self, max_downloads: Option<u32>) -> Self {
        self.max_downloads = max_downloads;
        self
    }

    pub fn with_permission(mut self, permission: SharePermission) -> Self {
        self.permission = permission;
        self
    }

    pub fn with_drop_limits(mut self, drop: Option<DropLimits>) -> Self {
        self.drop = drop;
        self
    }

    /// Expiry in unix seconds. A drop's expiry is stored with its limits
    /// (it has no grant to carry one); the repository sets it here.
    pub fn with_expires_at(mut self, expires_at: Option<u64>) -> Self {
        self.expires_at = expires_at;
        self
    }

    pub fn with_download_count(mut self, download_count: u64) -> Self {
        self.download_count = download_count;
        self
    }

    pub fn with_password(mut self, password_hash: Option<String>) -> Self {
        self.password_hash = password_hash;
        self
    }

    pub fn with_token(mut self, token: String) -> Self {
        self.token = token;
        self
    }

    pub fn is_expired(&self) -> bool {
        if let Some(expires_at) = self.expires_at {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("Time went backwards")
                .as_secs();

            return expires_at <= now;
        }

        false
    }

    pub fn increment_access_count(mut self) -> Self {
        self.access_count += 1;
        self
    }

    /// Returns whether this share requires a password to access.
    pub fn has_password(&self) -> bool {
        self.password_hash.is_some()
    }

    /// Returns a reference to the password hash, if one is set.
    ///
    /// Password verification should be performed externally via PasswordHasherPort
    /// to keep cryptographic dependencies out of the domain layer.
    pub fn password_hash(&self) -> Option<&str> {
        self.password_hash.as_deref()
    }
}

impl std::fmt::Display for ShareItemType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShareItemType::File => write!(f, "file"),
            ShareItemType::Folder => write!(f, "folder"),
        }
    }
}

impl TryFrom<&str> for ShareItemType {
    type Error = ShareError;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        // ASCII case-insensitive compare against the two literals instead of a
        // throwaway Unicode `to_lowercase()` String — byte-identical acceptance
        // for the ASCII targets "file"/"folder" (1 → 0 allocs/call).
        if s.eq_ignore_ascii_case("file") {
            Ok(ShareItemType::File)
        } else if s.eq_ignore_ascii_case("folder") {
            Ok(ShareItemType::Folder)
        } else {
            Err(ShareError::ValidationError(format!(
                "Invalid item type: {}",
                s
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_user_id() -> Uuid {
        Uuid::new_v4()
    }

    #[test]
    fn test_create_share() {
        let uid = test_user_id();
        let share = Share::new(
            "test_file_id".to_string(),
            None,
            ShareItemType::File,
            uid,
            None,
        )
        .unwrap();

        assert_eq!(share.item_id(), "test_file_id");
        assert_eq!(*share.item_type(), ShareItemType::File);
        assert_eq!(share.created_by(), uid);
        assert!(!share.has_password());
        assert!(share.expires_at().is_none());
        assert_eq!(share.access_count(), 0);
    }

    #[test]
    fn test_share_item_type_conversion() {
        assert_eq!(ShareItemType::File.to_string(), "file");
        assert_eq!(ShareItemType::Folder.to_string(), "folder");

        assert_eq!(
            ShareItemType::try_from("file").unwrap(),
            ShareItemType::File
        );
        assert_eq!(
            ShareItemType::try_from("folder").unwrap(),
            ShareItemType::Folder
        );
        assert_eq!(
            ShareItemType::try_from("FILE").unwrap(),
            ShareItemType::File
        );
        assert!(ShareItemType::try_from("invalid").is_err());
    }

    #[test]
    fn permission_parses_strictly_and_defaults_to_read() {
        assert_eq!(
            SharePermission::parse("read").unwrap(),
            SharePermission::Read
        );
        assert_eq!(
            SharePermission::parse("upload_only").unwrap(),
            SharePermission::UploadOnly
        );
        // An unknown level must never fall back to a readable link.
        assert!(SharePermission::parse("write").is_err());
        assert!(SharePermission::parse("READ").is_err());
        let share = Share::new(
            "f".into(),
            None,
            ShareItemType::Folder,
            test_user_id(),
            None,
        )
        .unwrap();
        assert_eq!(share.permission(), SharePermission::Read);
        assert!(!share.is_drop());
    }

    #[test]
    fn drop_limits_room_and_next_file_cap() {
        let mut d = DropLimits {
            max_file_bytes: 100,
            max_total_bytes: Some(250),
            max_files: Some(3),
            bytes_received: 200,
            files_received: 2,
        };
        assert!(d.has_room());
        // The total cap has 50 left, less than the per-file cap.
        assert_eq!(d.next_file_cap(), 50);
        d.files_received = 3;
        assert!(!d.has_room());
        d.files_received = 0;
        d.bytes_received = 250;
        assert!(!d.has_room());
        d.max_total_bytes = None;
        d.max_files = None;
        assert!(d.has_room());
        assert_eq!(d.next_file_cap(), 100);
    }

    #[test]
    fn test_has_password_with_hash() {
        let share = Share::new(
            "test_file_id".to_string(),
            None,
            ShareItemType::File,
            test_user_id(),
            Some("some_hash_value".to_string()),
        )
        .unwrap();

        assert!(share.has_password());
        assert_eq!(share.password_hash(), Some("some_hash_value"));
    }

    #[test]
    fn test_has_password_without_hash() {
        let share = Share::new(
            "test_file_id".to_string(),
            None,
            ShareItemType::File,
            test_user_id(),
            None,
        )
        .unwrap();

        assert!(!share.has_password());
        assert_eq!(share.password_hash(), None);
    }
}
