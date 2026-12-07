//! Upload-only public links ("drops"): an anonymous visitor adds files to
//! a folder and can do nothing else with it.
//!
//! **Who may call this.** Anyone holding the link's token, on the owning
//! tenant's hostname, while the link is open: the token IS the capability
//! (`POST /api/s/{token}/upload`, declared public in `routes.rs`). There
//! is no caller id. Everything that makes that safe is decided here:
//!
//! * **The token resolves like every public link**
//!   (`ShareService::resolve_token`): tenant row-level security, then the
//!   tenant's link policy. A token of another tenant, an unknown token, a
//!   read link, a link whose tenant switched drops off, a link whose
//!   folder is gone or whose creator can no longer write there: all are
//!   the same `NotFound`. The audit line carries the real reason.
//! * **Whose authority writes.** A drop holds NO grant. The file is
//!   written as the link's creator (`shares.created_by`), whose `Create`
//!   permission on the folder is re-checked on every upload, so removing
//!   the creator's access closes the link at once. When an owner departs
//!   and the drive is handed over, `created_by` moves to the successor
//!   with the rest of the drive (M2 phase B), and the link keeps working
//!   on the successor's authority.
//! * **Nothing can be read back.** The answer to a stored file is the
//!   word "received" and a size. No name, no id, no listing. A name that
//!   is already taken is renamed (`ConflictPolicy::Rename`), with the same
//!   answer as a name that was free, so the response is not an existence
//!   test. Nothing is ever overwritten or deleted through a drop.
//! * **Every limit that binds a member binds the visitor.** The link's
//!   own caps are reserved atomically ([`ShareDropPgRepository::reserve`]);
//!   then the creator's envelope, the drive's cap and the tenant's quota
//!   are checked by the same gate as any upload
//!   (`StorageUsageService::check_upload_quotas_by_folder`). "No room" is
//!   one answer whichever limit was hit.
//! * **Same write path.** The bytes were ingested into the tenant's blob
//!   namespace by the same pipeline as a member's upload; the file row is
//!   created by the same `FileUploadUseCase` (usage counters, lifecycle
//!   hooks, change notifications included).
//!
//! Design: `docs/architecture/public-links-and-drops.md`.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::dtos::share_dto::DropReceiptDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::file_ports::{FileUploadUseCase, StoredBlob};
use crate::application::services::file_upload_service::FileUploadService;
use crate::application::services::share_service::{LinkDoor, ShareService};
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::infrastructure::repositories::pg::share_drop_pg_repository::ShareDropPgRepository;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/// Longest file name a drop accepts, in bytes.
const MAX_NAME_BYTES: usize = 255;

/// Why a drop refused. Each maps to exactly one response
/// (`share_handler::upload_to_drop`); several internal reasons share one
/// variant on purpose.
#[derive(Debug)]
pub enum DropError {
    /// No such link here, as far as the visitor may know.
    NotFound,
    /// The link has expired.
    Expired,
    /// The link has a password the visitor has not given.
    PasswordRequired,
    /// The file is larger than the link accepts per file.
    TooLarge { max_file_bytes: u64 },
    /// The link, or the storage behind it, has no room for the file.
    NoRoom,
    /// The file name cannot be stored.
    BadName,
    /// Something failed that is not the visitor's doing.
    Internal(DomainError),
}

impl From<DomainError> for DropError {
    fn from(e: DomainError) -> Self {
        DropError::Internal(e)
    }
}

/// A visitor admitted to upload one file: what was checked, and the cap
/// to enforce while the bytes arrive.
#[derive(Debug, Clone)]
pub struct DropTicket {
    pub share_id: Uuid,
    pub folder_id: Uuid,
    /// The link's creator: the user the file is written as.
    pub acting_user: Uuid,
    /// The link's per-file cap: the ingest is cut off there. Whether the
    /// file fits what is left of the link's TOTAL is decided once its
    /// exact size is known, by [`ShareDropService::reserve`]; cutting
    /// the ingest off at the remainder instead would report a file that
    /// is simply too large as "no room".
    pub max_file_bytes: u64,
}

pub struct ShareDropService {
    shares: Arc<ShareService>,
    drops: Arc<ShareDropPgRepository>,
    authorization: Arc<PgAclEngine>,
    storage_usage: Option<Arc<StorageUsageService>>,
    uploads: Arc<FileUploadService>,
}

impl ShareDropService {
    pub fn new(
        shares: Arc<ShareService>,
        drops: Arc<ShareDropPgRepository>,
        authorization: Arc<PgAclEngine>,
        storage_usage: Option<Arc<StorageUsageService>>,
        uploads: Arc<FileUploadService>,
    ) -> Self {
        Self {
            shares,
            drops,
            authorization,
            storage_usage,
            uploads,
        }
    }

    fn refuse(reason: &'static str, share_id: Uuid, error: DropError) -> DropError {
        tracing::info!(
            target: "audit",
            event = "share.drop_rejected",
            reason = reason,
            share_id = %share_id,
            "👮🏻‍♂️ upload through a public link refused",
        );
        error
    }

    /// A name a visitor chose, made safe to store: the last path
    /// component, with nothing a client could mistake for a path.
    pub fn clean_name(raw: &str) -> Option<String> {
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
        if base.is_empty()
            || base == "."
            || base == ".."
            || base.len() > MAX_NAME_BYTES
            || base.chars().any(char::is_control)
        {
            return None;
        }
        Some(base.to_string())
    }

    /// Decide whether a visitor holding `token` (and maybe an unlock
    /// cookie) may upload a file now. Runs BEFORE any byte of the file is
    /// read.
    pub async fn admit(
        &self,
        token: &str,
        unlock_jwt: Option<&str>,
    ) -> Result<DropTicket, DropError> {
        // Unknown, other tenant's, or closed by tenant policy: audited by
        // `resolve_token` with the real reason.
        let share = match self.shares.resolve_token(token, LinkDoor::Upload).await {
            Ok(share) => share,
            Err(e) if e.kind == ErrorKind::NotFound => return Err(DropError::NotFound),
            Err(e) => return Err(e.into()),
        };
        let share_id = share.id();

        let Some(limits) = share.drop_limits().copied() else {
            // A read link's token is not an upload capability.
            return Err(Self::refuse("not_a_drop", share_id, DropError::NotFound));
        };
        if share.is_expired() {
            return Err(Self::refuse("expired", share_id, DropError::Expired));
        }
        if !self.shares.is_unlocked(&share, unlock_jwt) {
            return Err(Self::refuse(
                "password_required",
                share_id,
                DropError::PasswordRequired,
            ));
        }

        let Ok(folder_id) = Uuid::parse_str(share.item_id()) else {
            return Err(Self::refuse("folder_gone", share_id, DropError::NotFound));
        };
        let acting_user = share.created_by();

        // The creator's authority, as it is NOW. `check`, not `require`:
        // this is not the creator being denied something, and the refusal
        // is audited below under the drop's own event.
        if !self
            .authorization
            .check(
                Subject::User(acting_user),
                Permission::Create,
                Resource::Folder(folder_id),
            )
            .await?
        {
            return Err(Self::refuse(
                "creator_lost_access",
                share_id,
                DropError::NotFound,
            ));
        }
        // A deactivated account authorises nothing, whatever grants it
        // still holds. (A departed owner's links were handed to the
        // successor, who is the creator by now.)
        if !self.drops.user_is_active(acting_user).await? {
            return Err(Self::refuse(
                "creator_inactive",
                share_id,
                DropError::NotFound,
            ));
        }
        if !self.drops.folder_accepts_uploads(folder_id).await? {
            return Err(Self::refuse("folder_gone", share_id, DropError::NotFound));
        }
        if !limits.has_room() {
            return Err(Self::refuse("link_full", share_id, DropError::NoRoom));
        }

        Ok(DropTicket {
            share_id,
            folder_id,
            acting_user,
            max_file_bytes: limits.max_file_bytes,
        })
    }

    /// The file turned out larger than the link's per-file cap while
    /// its bytes arrived.
    pub fn refuse_over_cap(&self, ticket: &DropTicket) -> DropError {
        Self::refuse(
            "file_too_large",
            ticket.share_id,
            DropError::TooLarge {
                max_file_bytes: ticket.max_file_bytes,
            },
        )
    }

    /// Take the link's room for a file of the size now known, and check
    /// the quotas behind it. On `Err` nothing is reserved and the caller
    /// still owns the ingested blob (and must discard it).
    pub async fn reserve(&self, ticket: &DropTicket, size: u64) -> Result<(), DropError> {
        if size > ticket.max_file_bytes {
            return Err(self.refuse_over_cap(ticket));
        }
        if !self.drops.reserve(ticket.share_id, size).await? {
            // Lost a race for the last slot, or the link expired or was
            // revoked while the bytes arrived.
            return Err(Self::refuse(
                "link_full",
                ticket.share_id,
                DropError::NoRoom,
            ));
        }
        if let Some(usage) = &self.storage_usage
            && let Err(e) = usage
                .check_upload_quotas_by_folder(ticket.acting_user, ticket.folder_id, size)
                .await
        {
            self.release(ticket, size).await;
            return Err(match e.kind {
                // The gate audited which quota it was (`quota.exceeded`).
                ErrorKind::QuotaExceeded => {
                    Self::refuse("quota_exceeded", ticket.share_id, DropError::NoRoom)
                }
                ErrorKind::NotFound => {
                    Self::refuse("folder_gone", ticket.share_id, DropError::NotFound)
                }
                _ => DropError::Internal(e),
            });
        }
        Ok(())
    }

    async fn release(&self, ticket: &DropTicket, size: u64) {
        if let Err(e) = self.drops.release(ticket.share_id, size).await {
            // The link under-reports its remaining room until its owner
            // raises the cap: the safe direction, but worth knowing.
            tracing::error!(
                share_id = %ticket.share_id,
                size,
                error = %e,
                "could not release a drop reservation",
            );
        }
    }

    /// Create the file from a blob already ingested, after
    /// [`Self::reserve`]. Takes ownership of the blob's reference, as the
    /// upload service does.
    pub async fn store(
        &self,
        ticket: &DropTicket,
        name: String,
        content_type: String,
        blob: StoredBlob,
    ) -> Result<DropReceiptDto, DropError> {
        let size = blob.size;
        let file = match self
            .uploads
            .upload_file_streaming_on_conflict(
                name,
                Some(ticket.folder_id.to_string()),
                content_type,
                blob,
                ticket.acting_user,
                None,
                ConflictPolicy::Rename,
            )
            .await
        {
            Ok(file) => file,
            Err(e) => {
                self.release(ticket, size).await;
                return Err(match e.kind {
                    ErrorKind::QuotaExceeded => {
                        Self::refuse("quota_exceeded", ticket.share_id, DropError::NoRoom)
                    }
                    ErrorKind::NotFound => {
                        Self::refuse("folder_gone", ticket.share_id, DropError::NotFound)
                    }
                    ErrorKind::InvalidInput => {
                        Self::refuse("bad_name", ticket.share_id, DropError::BadName)
                    }
                    _ => DropError::Internal(e),
                });
            }
        };

        // Provenance. The file is stored and counted; failing the request
        // now would tell the visitor to send it again. Loud instead.
        match Uuid::parse_str(&file.id) {
            Ok(file_id) => {
                if let Err(e) = self
                    .drops
                    .record_upload(ticket.share_id, file_id, size)
                    .await
                {
                    tracing::error!(
                        share_id = %ticket.share_id,
                        file_id = %file_id,
                        error = %e,
                        "file received through a drop, but its provenance was not recorded",
                    );
                }
            }
            Err(_) => tracing::error!(
                share_id = %ticket.share_id,
                file_id = %file.id,
                "file received through a drop has no UUID id; provenance not recorded",
            ),
        }

        tracing::info!(
            target: "audit",
            event = "share.drop_received",
            share_id = %ticket.share_id,
            file_id = %file.id,
            folder_id = %ticket.folder_id,
            acting_user = %ticket.acting_user,
            size,
            "file received through an upload-only public link",
        );

        Ok(DropReceiptDto {
            received: true,
            size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ShareDropService;

    /// A visitor's file name is reduced to its last component and refused
    /// when nothing storable is left: a drop must not be a way to write
    /// outside its folder or to plant a name a client misreads.
    #[test]
    fn a_visitors_name_is_reduced_to_a_plain_file_name() {
        let clean = ShareDropService::clean_name;
        assert_eq!(clean("report.pdf").as_deref(), Some("report.pdf"));
        assert_eq!(clean("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(clean("C:\\Users\\a\\b.txt").as_deref(), Some("b.txt"));
        assert_eq!(clean("  spaced.txt ").as_deref(), Some("spaced.txt"));
        assert_eq!(clean(""), None);
        assert_eq!(clean("dir/"), None);
        assert_eq!(clean(".."), None);
        assert_eq!(clean("."), None);
        assert_eq!(clean("a\nb"), None);
        assert_eq!(clean(&"x".repeat(256)), None);
    }
}
