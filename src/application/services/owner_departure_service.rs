//! Owner departure: what happens to a user's files when an admin
//! deactivates, deletes or hands them over (M2 phase B; single-tenant
//! installs included).
//!
//! `AuthApplicationService` keeps the gates it already had — no acting
//! on yourself, no acting on anyone you do not outrank — and calls in
//! here for the files:
//!
//! * [`OwnerDepartureService::set_active`] — deactivation gives a
//!   successor custody (owner access to the personal files, ownership of
//!   shared drives left without an active owner); reactivation takes back
//!   exactly that. Nothing moves.
//! * [`OwnerDepartureService::hand_over_on_delete`] — inside the delete
//!   transaction, before the user row goes: the personal drive becomes an
//!   extra drive of the successor, so the `default_for_user` cascade no
//!   longer reaches it, and drives handed to the user earlier move on with
//!   it. Deleting a user deletes no files. A personal drive with nothing at
//!   all in it is removed instead of handed over (confirmed by the project
//!   owner, 2026-12-06).
//! * [`OwnerDepartureService::transfer_now`] — the same handover for a
//!   deactivated user who stays.
//!
//! The successor defaults to the admin acting. It must be an active,
//! internal user of the tenant other than the departing one, and a
//! handover is refused — nothing changes — when the successor's quota
//! cannot hold the drive's bytes. Every refusal is audited as
//! `user.handover_rejected`.
//!
//! Design: `docs/architecture/owner-departure.md`.

use std::sync::Arc;

use uuid::Uuid;

use crate::application::ports::owner_departure_ports::{
    DepartureChanges, DepartureResource, GrantMode, OwnerDeparturePort, PgTx, ReleaseScope,
    SuccessorState,
};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::entities::user::User;
use crate::domain::services::path_service::{normalize_storage_name_owned, validate_storage_name};

/// Which admin action a departure belongs to; named in audit lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepartureAction {
    Deactivate,
    Delete,
    Transfer,
}

impl DepartureAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Deactivate => "deactivate",
            Self::Delete => "delete",
            Self::Transfer => "transfer",
        }
    }
}

/// A personal drive a handover moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandedOverDrive {
    pub drive_id: Uuid,
    /// The root folder's (and so the drive's) name now: "<user>'s files"
    /// for the user's default drive; a drive handed to them earlier keeps
    /// its name unless the successor already has one like it.
    pub name: String,
    /// What it was called before; kept in the audit line.
    pub previous_name: String,
    /// Bytes moved from the departed user's envelope to the successor's.
    pub bytes: i64,
}

/// A completely empty personal drive removed at delete instead of being
/// handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedDrive {
    pub drive_id: Uuid,
    /// Its root folder's name; kept in the audit line.
    pub name: String,
}

/// What a handover did. Pass it to [`OwnerDepartureService::finish`]
/// once the transaction has committed.
#[derive(Debug, Clone)]
pub struct Handover {
    pub action: DepartureAction,
    pub departed_id: Uuid,
    pub successor_id: Uuid,
    pub caller_id: Uuid,
    /// The personal drives moved, the default one first. Empty when the
    /// user had none (an external user, or a transfer already done), or
    /// when every one was empty and removed.
    pub drives: Vec<HandedOverDrive>,
    /// Delete only: personal drives with nothing at all in them, removed
    /// rather than handed over, the default one first.
    pub removed_drives: Vec<RemovedDrive>,
    /// Shared drives the successor became an owner of.
    pub shared_drives: Vec<Uuid>,
    /// Custody of other departed users' files passed on from the
    /// departed user, when they were someone's successor themselves.
    pub custody_passed_on: usize,
    changes: DepartureChanges,
}

impl Handover {
    /// Bytes moved from the departed user's envelope to the successor's.
    pub fn bytes(&self) -> i64 {
        self.drives.iter().map(|d| d.bytes).sum()
    }
}

/// Why a successor cannot take over. `reason()` is the audit key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuccessorRefusal {
    NotFound,
    SelfTarget,
    Inactive,
    External,
}

impl SuccessorRefusal {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NotFound => "successor_not_found",
            Self::SelfTarget => "successor_is_departing_user",
            Self::Inactive => "successor_inactive",
            Self::External => "successor_external",
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::NotFound => "The successor is not a user of this organization.",
            Self::SelfTarget => "A user cannot be their own successor.",
            Self::Inactive => "The successor's account is deactivated.",
            Self::External => "An external user cannot be a successor.",
        }
    }
}

/// Who may take over: an active, internal user of the tenant (row-level
/// security hides every other tenant's users, so "not found" covers
/// them) other than the one departing.
pub fn check_successor(
    departed_id: Uuid,
    successor_id: Uuid,
    successor: Option<&SuccessorState>,
) -> Result<(), SuccessorRefusal> {
    if successor_id == departed_id {
        return Err(SuccessorRefusal::SelfTarget);
    }
    let Some(s) = successor else {
        return Err(SuccessorRefusal::NotFound);
    };
    if s.is_external {
        return Err(SuccessorRefusal::External);
    }
    if !s.active {
        return Err(SuccessorRefusal::Inactive);
    }
    Ok(())
}

/// Whether the successor's envelope holds `bytes` more. Version history
/// counts: the drive moves whole, and pruning someone's history to make a
/// handover fit would lose it. `Err(available)` when it does not fit.
pub fn check_successor_quota(successor: &SuccessorState, bytes: i64) -> Result<(), i64> {
    match successor.available_bytes() {
        Some(available) if bytes > available => Err(available),
        _ => Ok(()),
    }
}

/// Longest label kept in a handed-over drive's name.
const MAX_LABEL_CHARS: usize = 200;

/// "<user>'s files", made a valid storage name and distinct
/// (case-insensitively) from the drives the successor already has:
/// "<user>'s files (2)", "(3)", … on a clash.
pub fn handover_drive_name(label: &str, taken: &[String]) -> String {
    let cleaned: String = label
        .chars()
        .filter(|c| *c != '\0')
        .map(|c| if c == '/' || c == '\\' { '-' } else { c })
        .take(MAX_LABEL_CHARS)
        .collect();
    let cleaned = cleaned.trim();
    let label = if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "Former user"
    } else {
        cleaned
    };
    let base = normalize_storage_name_owned(format!("{label}'s files"));
    debug_assert!(validate_storage_name(&base).is_ok());
    distinct_drive_name(base, taken)
}

/// `base`, or "`base` (2)", "(3)", … — the first that is distinct
/// (case-insensitively) from `taken`. A drive handed over a second time
/// keeps its name this way unless the new owner already has one like it.
pub fn distinct_drive_name(base: String, taken: &[String]) -> String {
    let taken: Vec<String> = taken.iter().map(|t| t.to_lowercase()).collect();
    let free = |name: &str| !taken.contains(&name.to_lowercase());
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base} ({n})"))
        .find(|name| free(name))
        .expect("an unbounded counter always finds a free name")
}

pub struct OwnerDepartureService {
    port: Arc<dyn OwnerDeparturePort>,
}

impl OwnerDepartureService {
    pub fn new(port: Arc<dyn OwnerDeparturePort>) -> Self {
        Self { port }
    }

    /// Activate or deactivate `user`, with custody, in one transaction.
    ///
    /// The caller has already passed `AuthApplicationService`'s gates.
    /// Deactivating an active user gives `successor_id` (default: the
    /// caller) custody; reactivating takes it back. Setting the state a
    /// user already has only writes the flag.
    pub async fn set_active(
        &self,
        caller_id: Uuid,
        user: &User,
        active: bool,
        successor_id: Option<Uuid>,
    ) -> Result<(), DomainError> {
        if active && successor_id.is_some() {
            return Err(DomainError::validation_error(
                "successor_id applies only when deactivating a user",
            ));
        }
        let departed = user.id();
        let mut tx = self.port.begin().await?;
        let mut changes = DepartureChanges::default();
        let mut granted: Option<(Uuid, usize)> = None;
        let mut released = 0usize;

        if !active && user.is_active() {
            let successor = successor_id.unwrap_or(caller_id);
            let personal = self.port.lock_personal_drives(&mut tx, departed).await?;
            let state = self.port.lock_successor(&mut tx, successor).await?;
            self.require_successor(
                DepartureAction::Deactivate,
                caller_id,
                departed,
                successor,
                state.as_ref(),
            )?;

            let mut resources: Vec<DepartureResource> = personal
                .iter()
                .map(|drive| DepartureResource::Folder(drive.root_folder_id))
                .collect();
            for drive_id in self
                .port
                .sole_owned_shared_drives(&mut tx, departed)
                .await?
            {
                resources.push(DepartureResource::Drive(drive_id));
            }
            for resource in &resources {
                if self
                    .port
                    .grant_owner(
                        &mut tx,
                        departed,
                        successor,
                        caller_id,
                        *resource,
                        GrantMode::Custody,
                    )
                    .await?
                {
                    changes.touch_resource(*resource);
                }
            }
            // Custody the departing user held for others passes on, so it
            // does not sit with an account nobody can sign in to.
            let passed = self
                .pass_on_custody(&mut tx, departed, successor, caller_id, &mut changes)
                .await?;
            changes.touch_user(successor);
            granted = Some((successor, resources.len() + passed));
        } else if active && !user.is_active() {
            for resource in self
                .port
                .release_custody(&mut tx, departed, ReleaseScope::All)
                .await?
            {
                changes.touch_resource(resource);
                released += 1;
            }
        }

        self.port.set_active(&mut tx, departed, active).await?;
        tx.commit()
            .await
            .map_err(|e| DomainError::internal_error("OwnerDeparture", format!("commit: {e}")))?;
        self.port.invalidate(&changes).await;

        if let Some((successor, resources)) = granted {
            tracing::info!(
                target: "audit",
                event = "user.custody_granted",
                caller_id = %caller_id,
                user_id = %departed,
                successor_id = %successor,
                resources,
                "🔑 {} deactivated; {} has custody of their files",
                user.display_for_audit(),
                successor,
            );
        } else if active && !user.is_active() {
            tracing::info!(
                target: "audit",
                event = "user.custody_released",
                caller_id = %caller_id,
                user_id = %departed,
                grants_taken_back = released,
                "🔑 {} reactivated; custody of their files taken back",
                user.display_for_audit(),
            );
        }
        Ok(())
    }

    /// The delete-time handover. Runs inside `tx`, the transaction that
    /// then dispatches the lifecycle hooks and deletes the user row; call
    /// [`Self::finish`] after it commits.
    pub async fn hand_over_on_delete(
        &self,
        tx: &mut PgTx<'_>,
        departed: &User,
        successor_id: Uuid,
        caller_id: Uuid,
    ) -> Result<Handover, DomainError> {
        self.hand_over(
            tx,
            DepartureAction::Delete,
            departed,
            successor_id,
            caller_id,
        )
        .await
    }

    /// "Transfer now": hand a deactivated user's personal drive over
    /// without deleting them. An active user's drive is not taken from
    /// under them — deactivate first.
    pub async fn transfer_now(
        &self,
        caller_id: Uuid,
        departed: &User,
        successor_id: Option<Uuid>,
    ) -> Result<Handover, DomainError> {
        let successor_id = successor_id.unwrap_or(caller_id);
        if departed.is_active() {
            Self::audit_refusal(
                DepartureAction::Transfer,
                "user_active",
                caller_id,
                departed.id(),
                successor_id,
            );
            return Err(DomainError::new(
                ErrorKind::Conflict,
                "User",
                "Deactivate the user before handing their files over.",
            ));
        }
        let mut tx = self.port.begin().await?;
        let handover = self
            .hand_over(
                &mut tx,
                DepartureAction::Transfer,
                departed,
                successor_id,
                caller_id,
            )
            .await?;
        if handover.drives.is_empty() {
            Self::audit_refusal(
                DepartureAction::Transfer,
                "no_personal_drive",
                caller_id,
                departed.id(),
                successor_id,
            );
            return Err(DomainError::new(
                ErrorKind::Conflict,
                "User",
                "This user has no personal drive to hand over.",
            ));
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::internal_error("OwnerDeparture", format!("commit: {e}")))?;
        self.finish(&handover).await;
        Ok(handover)
    }

    /// After the handover's transaction committed: drop the caches it
    /// made stale and write its audit line.
    pub async fn finish(&self, handover: &Handover) {
        self.port.invalidate(&handover.changes).await;
        if !handover.removed_drives.is_empty() {
            let drive_ids: Vec<String> = handover
                .removed_drives
                .iter()
                .map(|d| d.drive_id.to_string())
                .collect();
            let drive_names: Vec<&str> = handover
                .removed_drives
                .iter()
                .map(|d| d.name.as_str())
                .collect();
            tracing::info!(
                target: "audit",
                event = "user.empty_drives_removed",
                action = handover.action.as_str(),
                caller_id = %handover.caller_id,
                user_id = %handover.departed_id,
                successor_id = %handover.successor_id,
                drive_ids = ?drive_ids,
                drive_names = ?drive_names,
                "🗑 {} empty personal drive(s) of {} removed instead of handed over",
                drive_ids.len(),
                handover.departed_id,
            );
        }
        if handover.drives.is_empty()
            && handover.shared_drives.is_empty()
            && handover.custody_passed_on == 0
        {
            // Nothing changed hands (an external user, or one whose drives
            // were transferred already): `user.deleted` says the rest.
            return;
        }
        // One line per handover: ids, names before and after, in order.
        let drive_ids: Vec<String> = handover
            .drives
            .iter()
            .map(|d| d.drive_id.to_string())
            .collect();
        let drive_names: Vec<&str> = handover.drives.iter().map(|d| d.name.as_str()).collect();
        let previous_names: Vec<&str> = handover
            .drives
            .iter()
            .map(|d| d.previous_name.as_str())
            .collect();
        tracing::info!(
            target: "audit",
            event = "user.files_handed_over",
            action = handover.action.as_str(),
            caller_id = %handover.caller_id,
            user_id = %handover.departed_id,
            successor_id = %handover.successor_id,
            drive_ids = ?drive_ids,
            bytes = handover.bytes(),
            drive_names = ?drive_names,
            previous_names = ?previous_names,
            shared_drives = handover.shared_drives.len(),
            custody_passed_on = handover.custody_passed_on,
            "🔑 files of {} handed over to {}",
            handover.departed_id,
            handover.successor_id,
        );
    }

    async fn hand_over(
        &self,
        tx: &mut PgTx<'_>,
        action: DepartureAction,
        departed: &User,
        successor_id: Uuid,
        caller_id: Uuid,
    ) -> Result<Handover, DomainError> {
        let departed_id = departed.id();
        // Drive rows, then user rows: the order every usage write takes.
        let personal = self.port.lock_personal_drives(tx, departed_id).await?;
        let state = self.port.lock_successor(tx, successor_id).await?;
        let successor =
            self.require_successor(action, caller_id, departed_id, successor_id, state.as_ref())?;

        let mut changes = DepartureChanges::default();
        // Custody on the root folders is superseded by owning the drives,
        // and ends with a drive removed below. Released first, so custody
        // alone never makes a drive look in use; a refusal further down
        // rolls this back with everything else.
        for resource in self
            .port
            .release_custody(tx, departed_id, ReleaseScope::PersonalOnly)
            .await?
        {
            changes.touch_resource(resource);
        }

        // On delete, a personal drive with nothing at all in it is
        // removed instead of handed over: the successor would only
        // collect an empty "<user>'s files" per departed user. Confirmed
        // by the project owner, 2026-12-06 (owner-departure.md § Empty
        // drives are removed at delete).
        // The emptiness test and the removal are one statement on the
        // drive rows locked above. "Transfer now" keeps the account, so
        // it hands every drive over as before.
        let mut removed_drives = Vec::new();
        let personal = if action == DepartureAction::Delete {
            let mut kept = Vec::with_capacity(personal.len());
            for drive in personal {
                if self.port.remove_if_empty(tx, departed_id, &drive).await? {
                    changes.touch_resource(DepartureResource::Drive(drive.drive_id));
                    removed_drives.push(RemovedDrive {
                        drive_id: drive.drive_id,
                        name: drive.root_name,
                    });
                } else {
                    kept.push(drive);
                }
            }
            kept
        } else {
            personal
        };

        let needed: i64 = personal.iter().map(|d| d.used_bytes).sum();
        if !personal.is_empty()
            && let Err(available) = check_successor_quota(successor, needed)
        {
            let drive_ids: Vec<String> = personal.iter().map(|d| d.drive_id.to_string()).collect();
            tracing::info!(
                target: "audit",
                event = "user.handover_rejected",
                reason = "successor_quota",
                action = action.as_str(),
                caller_id = %caller_id,
                user_id = %departed_id,
                successor_id = %successor_id,
                drive_ids = ?drive_ids,
                needed_bytes = needed,
                available_bytes = available,
                "👮🏻‍♂️ handover refused: the successor's quota cannot hold the drives",
            );
            return Err(DomainError::quota_exceeded(format!(
                "The successor's storage quota cannot hold this user's files \
                 ({needed} bytes needed, {available} available). Choose \
                 another successor or raise their quota."
            )));
        }

        let mut drives = Vec::with_capacity(personal.len());
        if !personal.is_empty() {
            let mut taken = self.port.drive_names_of(tx, successor_id).await?;
            for drive in personal {
                let name = if drive.default {
                    handover_drive_name(&departed.display_full(false), &taken)
                } else {
                    distinct_drive_name(drive.root_name.clone(), &taken)
                };
                self.port
                    .transfer_drive(tx, departed_id, successor_id, caller_id, &drive, &name)
                    .await?;
                changes.touch_resource(DepartureResource::Drive(drive.drive_id));
                taken.push(name.clone());
                drives.push(HandedOverDrive {
                    drive_id: drive.drive_id,
                    name,
                    previous_name: drive.root_name,
                    bytes: drive.used_bytes,
                });
            }
            changes.touch_user(departed_id);
            changes.touch_user(successor_id);
        }

        // On delete the user's grants go with them: shared drives they
        // alone owned get the successor as owner for good, and custody
        // they held for others passes on. A transfer leaves both alone —
        // the user is still there, deactivated, and reactivation must be
        // able to give back what deactivation recorded.
        let mut shared_drives = Vec::new();
        let mut custody_passed_on = 0;
        if action == DepartureAction::Delete {
            for drive_id in self.port.sole_owned_shared_drives(tx, departed_id).await? {
                let resource = DepartureResource::Drive(drive_id);
                if self
                    .port
                    .grant_owner(
                        tx,
                        departed_id,
                        successor_id,
                        caller_id,
                        resource,
                        GrantMode::Permanent,
                    )
                    .await?
                {
                    changes.touch_resource(resource);
                }
                shared_drives.push(drive_id);
            }
            custody_passed_on = self
                .pass_on_custody(tx, departed_id, successor_id, caller_id, &mut changes)
                .await?;
            changes.touch_user(successor_id);
        }

        Ok(Handover {
            action,
            departed_id,
            successor_id,
            caller_id,
            drives,
            removed_drives,
            shared_drives,
            custody_passed_on,
            changes,
        })
    }

    /// Give `successor` the custody `departed` held for other departed
    /// users, recorded against those users so their reactivation still
    /// takes it back. Returns how many grants passed on.
    async fn pass_on_custody(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        successor: Uuid,
        caller_id: Uuid,
        changes: &mut DepartureChanges,
    ) -> Result<usize, DomainError> {
        let held = self.port.custody_held_by(tx, departed).await?;
        let mut passed = 0;
        for (original, resource) in held {
            if original == successor {
                // Custody of the successor's own files: they are not
                // their own custodian.
                continue;
            }
            if self
                .port
                .grant_owner(
                    tx,
                    original,
                    successor,
                    caller_id,
                    resource,
                    GrantMode::Custody,
                )
                .await?
            {
                changes.touch_resource(resource);
                passed += 1;
            }
        }
        Ok(passed)
    }

    fn require_successor<'s>(
        &self,
        action: DepartureAction,
        caller_id: Uuid,
        departed_id: Uuid,
        successor_id: Uuid,
        state: Option<&'s SuccessorState>,
    ) -> Result<&'s SuccessorState, DomainError> {
        match check_successor(departed_id, successor_id, state) {
            Ok(()) => Ok(state.expect("check_successor refuses a missing successor")),
            Err(refusal) => {
                Self::audit_refusal(
                    action,
                    refusal.reason(),
                    caller_id,
                    departed_id,
                    successor_id,
                );
                Err(DomainError::validation_error(refusal.message()))
            }
        }
    }

    fn audit_refusal(
        action: DepartureAction,
        reason: &'static str,
        caller_id: Uuid,
        departed_id: Uuid,
        successor_id: Uuid,
    ) {
        tracing::info!(
            target: "audit",
            event = "user.handover_rejected",
            reason,
            action = action.as_str(),
            caller_id = %caller_id,
            user_id = %departed_id,
            successor_id = %successor_id,
            "👮🏻‍♂️ {} refused: {reason}",
            action.as_str(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(active: bool, external: bool, used: i64, quota: i64) -> SuccessorState {
        SuccessorState {
            id: Uuid::new_v4(),
            active,
            is_external: external,
            storage_used_bytes: used,
            storage_quota_bytes: quota,
        }
    }

    #[test]
    fn a_successor_is_an_active_internal_other_user() {
        let departed = Uuid::new_v4();
        let s = state(true, false, 0, 0);
        assert_eq!(check_successor(departed, s.id, Some(&s)), Ok(()));
        assert_eq!(
            check_successor(departed, departed, Some(&s)),
            Err(SuccessorRefusal::SelfTarget)
        );
        assert_eq!(
            check_successor(departed, Uuid::new_v4(), None),
            Err(SuccessorRefusal::NotFound)
        );
        let inactive = state(false, false, 0, 0);
        assert_eq!(
            check_successor(departed, inactive.id, Some(&inactive)),
            Err(SuccessorRefusal::Inactive)
        );
        let external = state(true, true, 0, 0);
        assert_eq!(
            check_successor(departed, external.id, Some(&external)),
            Err(SuccessorRefusal::External)
        );
    }

    #[test]
    fn refusal_reasons_are_stable_audit_keys() {
        // Log aggregators key off these; a rename is a breaking change.
        assert_eq!(SuccessorRefusal::NotFound.reason(), "successor_not_found");
        assert_eq!(
            SuccessorRefusal::SelfTarget.reason(),
            "successor_is_departing_user"
        );
        assert_eq!(SuccessorRefusal::Inactive.reason(), "successor_inactive");
        assert_eq!(SuccessorRefusal::External.reason(), "successor_external");
    }

    #[test]
    fn the_quota_must_hold_every_byte_of_the_drive() {
        // Unlimited.
        assert_eq!(
            check_successor_quota(&state(true, false, 10, 0), 1 << 40),
            Ok(())
        );
        // Exactly fits.
        assert_eq!(
            check_successor_quota(&state(true, false, 60, 100), 40),
            Ok(())
        );
        // One byte over: refused, with what is available.
        assert_eq!(
            check_successor_quota(&state(true, false, 60, 100), 41),
            Err(40)
        );
        // An empty drive always fits, even for a successor already over.
        assert_eq!(
            check_successor_quota(&state(true, false, 150, 100), 0),
            Ok(())
        );
    }

    #[test]
    fn the_drive_is_named_for_the_user_and_kept_distinct() {
        assert_eq!(handover_drive_name("alice", &[]), "alice's files");
        assert_eq!(
            handover_drive_name("Alice Smith", &["Personal".into()]),
            "Alice Smith's files"
        );
        // Case-insensitive clash with a drive the successor already has.
        assert_eq!(
            handover_drive_name("alice", &["ALICE'S FILES".into()]),
            "alice's files (2)"
        );
        assert_eq!(
            handover_drive_name(
                "alice",
                &["alice's files".into(), "alice's files (2)".into()]
            ),
            "alice's files (3)"
        );
    }

    #[test]
    fn a_drive_handed_over_again_keeps_its_name_unless_it_clashes() {
        assert_eq!(
            distinct_drive_name("dana's files".into(), &["Personal".into()]),
            "dana's files"
        );
        assert_eq!(
            distinct_drive_name("dana's files".into(), &["Dana's Files".into()]),
            "dana's files (2)"
        );
    }

    #[test]
    fn the_drive_name_is_always_a_valid_storage_name() {
        for label in ["a/b\\c", "", "  ", ".", "..", "x\0y", "bob"] {
            let name = handover_drive_name(label, &[]);
            assert!(validate_storage_name(&name).is_ok(), "{label:?} → {name:?}");
        }
        assert_eq!(handover_drive_name("a/b\\c", &[]), "a-b-c's files");
        assert_eq!(handover_drive_name("", &[]), "Former user's files");
        let long = "x".repeat(1000);
        assert_eq!(
            handover_drive_name(&long, &[]).chars().count(),
            MAX_LABEL_CHARS + "'s files".len()
        );
    }
}
