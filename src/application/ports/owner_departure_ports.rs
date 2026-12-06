//! Owner departure: what happens to a user's files when an admin
//! deactivates or deletes them (multi-tenant fork, M2 phase B; it applies
//! to single-tenant installs too).
//!
//! * **Deactivation moves nothing.** A successor gets owner-level access
//!   to the user's personal files at once (an owner grant on the root
//!   folder of each of their personal drives) and becomes an owner of
//!   every shared drive the user leaves without an active owner. Each
//!   grant this creates or upgrades is recorded, and reactivation takes
//!   back exactly those.
//! * **Deletion, or an admin "transfer now", hands the personal drives
//!   over whole.** The default one becomes an extra drive of the
//!   successor, named "<user>'s files"; drives handed to the user earlier
//!   move on under their own names. Ids, links, grants, trash and version
//!   history are kept and nothing is copied. Their bytes move from the
//!   user's quota to the successor's; if the successor's quota cannot hold
//!   them the handover is refused and nothing changes.
//! * **On delete, a completely empty personal drive is removed instead**
//!   (no files, no folders besides its root, nothing in trash, no
//!   versions, no grants or links for anyone else). Confirmed by the
//!   project owner, 2026-12-06.
//!
//! Every method that takes a transaction runs inside the caller's, so the
//! departure commits or rolls back with the user's own change (the
//! `active` flip, the `DELETE`). Lock order is the drive rows, then user
//! rows — the order every usage write follows.
//!
//! Design: `docs/architecture/owner-departure.md`.

use async_trait::async_trait;
use uuid::Uuid;

use crate::common::errors::DomainError;

/// A Postgres transaction, as the user-lifecycle hooks take it.
pub type PgTx<'c> = sqlx::Transaction<'c, sqlx::Postgres>;

/// The successor as the handover sees it, read under a row lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuccessorState {
    pub id: Uuid,
    pub active: bool,
    pub is_external: bool,
    /// Personal envelope in use.
    pub storage_used_bytes: i64,
    /// Personal envelope; `<= 0` = unlimited (as everywhere else).
    pub storage_quota_bytes: i64,
}

impl SuccessorState {
    /// Bytes the successor can still take on, `None` = unlimited.
    pub fn available_bytes(&self) -> Option<i64> {
        (self.storage_quota_bytes > 0)
            .then(|| (self.storage_quota_bytes - self.storage_used_bytes).max(0))
    }
}

/// One of a user's personal drives, read under a row lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonalDrive {
    pub drive_id: Uuid,
    /// The user's default drive (`default_for_user`). Otherwise a drive
    /// handed over to them when someone else departed.
    pub default: bool,
    pub root_folder_id: Uuid,
    /// The root folder's name, which is the drive's display name.
    pub root_name: String,
    /// Files (trashed included) plus versions — what the drive charges
    /// its owner's envelope.
    pub used_bytes: i64,
}

/// What a departure grant is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepartureResource {
    /// The root folder of one of the departed user's personal drives
    /// (custody).
    Folder(Uuid),
    /// A shared drive, or a handed-over personal drive.
    Drive(Uuid),
}

impl DepartureResource {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Folder(_) => "folder",
            Self::Drive(_) => "drive",
        }
    }

    pub fn id(&self) -> Uuid {
        match self {
            Self::Folder(id) | Self::Drive(id) => *id,
        }
    }
}

/// Whether a grant given to the successor is undone on reactivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantMode {
    /// Deactivation: recorded, and taken back on reactivation.
    Custody,
    /// Deletion: the user is gone, so nothing will be taken back.
    Permanent,
}

/// Which recorded custody grants to take back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseScope {
    /// Reactivation: every grant.
    All,
    /// A handover of the personal drives: only the custody on their root
    /// folders, which the drives' new owner no longer needs. Shared-drive
    /// custody stays until reactivation (or for good, on deletion).
    PersonalOnly,
}

/// What a departure changed, for the cache flush after commit and the
/// audit line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepartureChanges {
    /// Drives whose membership changed.
    pub drives: Vec<Uuid>,
    /// Whether any folder grant changed (flushes the cascade cache).
    pub folder_grants: bool,
    /// Users whose readable drive list changed.
    pub users: Vec<Uuid>,
}

impl DepartureChanges {
    pub fn is_empty(&self) -> bool {
        self.drives.is_empty() && !self.folder_grants && self.users.is_empty()
    }

    pub fn touch_resource(&mut self, resource: DepartureResource) {
        match resource {
            DepartureResource::Folder(_) => self.folder_grants = true,
            DepartureResource::Drive(id) => {
                if !self.drives.contains(&id) {
                    self.drives.push(id);
                }
            }
        }
    }

    pub fn touch_user(&mut self, user: Uuid) {
        if !self.users.contains(&user) {
            self.users.push(user);
        }
    }

    pub fn merge(&mut self, other: DepartureChanges) {
        for d in other.drives {
            self.touch_resource(DepartureResource::Drive(d));
        }
        self.folder_grants |= other.folder_grants;
        for u in other.users {
            self.touch_user(u);
        }
    }
}

/// Persistence for owner departure. The decisions (who may be a
/// successor, whether their quota holds the bytes, what the drive is
/// called) are `OwnerDepartureService`'s; this only reads and writes.
#[async_trait]
pub trait OwnerDeparturePort: Send + Sync {
    /// Open a transaction for a departure that is not part of a wider one
    /// (deactivation, reactivation, transfer now).
    async fn begin(&self) -> Result<PgTx<'static>, DomainError>;

    /// The user's personal drives, locked: the default one first, then
    /// any handed over to them earlier (personal, nobody's default, the
    /// user its owner). Personal drives have exactly one owner, so these
    /// are the user's alone. Call before [`Self::lock_successor`]: drive
    /// rows before user rows.
    async fn lock_personal_drives(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<PersonalDrive>, DomainError>;

    /// The successor, locked. `None`: no such user in this tenant.
    async fn lock_successor(
        &self,
        tx: &mut PgTx<'_>,
        successor_id: Uuid,
    ) -> Result<Option<SuccessorState>, DomainError>;

    /// Shared drives `user_id` owns that have no OTHER active owner — no
    /// active user holding the owner role, directly or through a group.
    async fn sole_owned_shared_drives(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<Uuid>, DomainError>;

    /// Give `successor` the owner role on `resource`. Under
    /// [`GrantMode::Custody`] the grant created (or upgraded from a lesser
    /// role) is recorded against `departed`. Returns `false` when the
    /// successor already held it.
    async fn grant_owner(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        successor: Uuid,
        caller: Uuid,
        resource: DepartureResource,
        mode: GrantMode,
    ) -> Result<bool, DomainError>;

    /// Take back the custody grants recorded against `departed` (all, or
    /// only the personal drives' root folders') and forget them. A grant someone
    /// removed or changed in the meantime is left as they left it.
    /// Returns the resources whose grants were taken back.
    async fn release_custody(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        scope: ReleaseScope,
    ) -> Result<Vec<DepartureResource>, DomainError>;

    /// Custody `user_id` holds for OTHER departed users, as
    /// `(departed, resource)`: when a custodian departs in turn, their
    /// successor takes it over rather than it ending with them.
    async fn custody_held_by(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<(Uuid, DepartureResource)>, DomainError>;

    /// Root-folder names of the drives `user_id` holds a grant on, to
    /// keep a handed-over drive's name distinct.
    async fn drive_names_of(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<String>, DomainError>;

    /// Delete only: remove `drive` if it is completely empty, and say
    /// whether it was. Empty means no file rows (trashed or not, with a
    /// folder or without one), no folder rows besides the root, and no
    /// grant or public link on the drive or its root for anyone but
    /// `owner`. Trash and versions need no test of their own: trash is a
    /// flag on those rows, and a version belongs to a file row. The test
    /// and the removal are one statement, on a drive row locked by
    /// [`Self::lock_personal_drives`] in the same transaction, so nothing
    /// can land in the drive in between: inserting or moving a file or
    /// folder into it waits on that lock, then finds the drive gone. The
    /// statement deletes no file: a drive that is not empty is left as it
    /// is, and `false` comes back.
    async fn remove_if_empty(
        &self,
        tx: &mut PgTx<'_>,
        owner: Uuid,
        drive: &PersonalDrive,
    ) -> Result<bool, DomainError>;

    /// Make `drive` an extra drive of `successor`: no longer anyone's
    /// default, `departed`'s owner grant replaced by `successor`'s, its
    /// bytes moved between the two envelopes, its root renamed in place
    /// (no id changes) to `new_name` when that differs, and its public
    /// links managed by `successor`.
    async fn transfer_drive(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        successor: Uuid,
        caller: Uuid,
        drive: &PersonalDrive,
        new_name: &str,
    ) -> Result<(), DomainError>;

    /// Flip `auth.users.active` inside the departure's transaction.
    async fn set_active(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
        active: bool,
    ) -> Result<(), DomainError>;

    /// Drop the in-process authorization and drive caches the departure
    /// made stale. Call after commit.
    async fn invalidate(&self, changes: &DepartureChanges);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn successor(used: i64, quota: i64) -> SuccessorState {
        SuccessorState {
            id: Uuid::nil(),
            active: true,
            is_external: false,
            storage_used_bytes: used,
            storage_quota_bytes: quota,
        }
    }

    #[test]
    fn a_non_positive_quota_is_unlimited() {
        assert_eq!(successor(5, 0).available_bytes(), None);
        assert_eq!(successor(5, -1).available_bytes(), None);
        assert_eq!(successor(5, 12).available_bytes(), Some(7));
        // Already over (an admin lowered the quota): nothing, not negative.
        assert_eq!(successor(20, 12).available_bytes(), Some(0));
    }

    #[test]
    fn changes_deduplicate_and_merge() {
        let d = Uuid::new_v4();
        let u = Uuid::new_v4();
        let mut a = DepartureChanges::default();
        assert!(a.is_empty());
        a.touch_resource(DepartureResource::Drive(d));
        a.touch_resource(DepartureResource::Drive(d));
        a.touch_user(u);
        let mut b = DepartureChanges::default();
        b.touch_resource(DepartureResource::Folder(Uuid::new_v4()));
        b.touch_user(u);
        a.merge(b);
        assert_eq!(a.drives, vec![d]);
        assert_eq!(a.users, vec![u]);
        assert!(a.folder_grants);
    }
}
