//! PostgreSQL side of owner departure ([`OwnerDeparturePort`]).
//!
//! Reads and writes only: who may be a successor, whether their quota
//! holds the bytes and what the handed-over drive is called are decided
//! by `OwnerDepartureService`. Every method that takes a transaction runs
//! in the caller's, so a refusal later in the same flow rolls all of it
//! back. Row-level security confines every statement to the caller's
//! tenant, as everywhere else.
//!
//! Design: `docs/architecture/owner-departure.md`.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::application::ports::owner_departure_ports::{
    DepartureChanges, DepartureResource, GrantMode, OwnerDeparturePort, PersonalDrive, PgTx,
    ReleaseScope, SuccessorState,
};
use crate::common::errors::DomainError;
use crate::domain::services::authorization::Subject;
use crate::infrastructure::repositories::pg::DrivePgRepository;
use crate::infrastructure::repositories::pg::pg_error;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

pub struct OwnerDeparturePgRepository {
    pool: Arc<PgPool>,
    authorization: Arc<PgAclEngine>,
    drives: Arc<DrivePgRepository>,
}

impl OwnerDeparturePgRepository {
    pub fn new(
        pool: Arc<PgPool>,
        authorization: Arc<PgAclEngine>,
        drives: Arc<DrivePgRepository>,
    ) -> Self {
        Self {
            pool,
            authorization,
            drives,
        }
    }

    fn map_err(what: &str, e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend(
                "OwnerDeparture",
                format!("Database unavailable: {e}"),
            );
        }
        DomainError::database_error(format!("owner departure {what}: {e}"))
    }

    /// Make `successor` an owner of `resource`, with no expiry. Returns
    /// the grant and what it was before — `None` when it did not exist,
    /// `Some((role, expiry))` when an existing grant was upgraded — or
    /// `Ok(None)` when the successor already held exactly that.
    async fn upsert_owner(
        tx: &mut PgTx<'_>,
        successor: Uuid,
        caller: Uuid,
        resource: DepartureResource,
    ) -> Result<Option<(Uuid, Option<(String, Option<DateTime<Utc>>)>)>, DomainError> {
        let existing: Option<(Uuid, String, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT id, role::text, expires_at
               FROM storage.role_grants
              WHERE subject_type = 'user' AND subject_id = $1
                AND resource_type = $2 AND resource_id = $3
                FOR UPDATE",
        )
        .bind(successor)
        .bind(resource.kind())
        .bind(resource.id())
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| Self::map_err("read grant", e))?;

        match existing {
            Some((_, role, None)) if role == "owner" => Ok(None),
            Some((id, role, expires_at)) => {
                // `granted_by` is provenance: who gave the grant it was.
                // Left alone, so taking custody back restores the row
                // exactly.
                sqlx::query(
                    "UPDATE storage.role_grants
                        SET role = 'owner', expires_at = NULL
                      WHERE id = $1",
                )
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(|e| Self::map_err("upgrade grant", e))?;
                Ok(Some((id, Some((role, expires_at)))))
            }
            None => {
                let id: Uuid = sqlx::query_scalar(
                    "INSERT INTO storage.role_grants
                         (subject_type, subject_id, resource_type, resource_id, role, granted_by)
                     VALUES ('user', $1, $2, $3, 'owner', $4)
                     RETURNING id",
                )
                .bind(successor)
                .bind(resource.kind())
                .bind(resource.id())
                .bind(caller)
                .fetch_one(&mut **tx)
                .await
                .map_err(|e| Self::map_err("insert grant", e))?;
                Ok(Some((id, None)))
            }
        }
    }
}

fn to_resource(kind: &str, id: Uuid) -> Option<DepartureResource> {
    match kind {
        "folder" => Some(DepartureResource::Folder(id)),
        "drive" => Some(DepartureResource::Drive(id)),
        _ => None,
    }
}

#[async_trait]
impl OwnerDeparturePort for OwnerDeparturePgRepository {
    async fn begin(&self) -> Result<PgTx<'static>, DomainError> {
        self.pool
            .begin()
            .await
            .map_err(|e| Self::map_err("begin", e))
    }

    async fn lock_personal_drives(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<PersonalDrive>, DomainError> {
        // The default drive by `default_for_user` (unique, indexed); the
        // handed-over ones through the user's owner grants (the grants'
        // subject index), which is how they belong to anyone at all.
        let rows: Vec<(Uuid, bool, Uuid, String, i64)> = sqlx::query_as(
            "SELECT d.id, d.default_for_user IS NOT NULL, f.id, f.name, d.used_bytes
               FROM storage.drives d
               JOIN storage.folders f
                 ON f.id = d.root_folder_id AND f.tenant_id = d.tenant_id
              WHERE d.kind = 'personal'
                AND (d.default_for_user = $1
                     OR (d.default_for_user IS NULL AND d.id IN (
                            SELECT g.resource_id
                              FROM storage.role_grants g
                             WHERE g.subject_type = 'user' AND g.subject_id = $1
                               AND g.resource_type = 'drive' AND g.role = 'owner')))
              ORDER BY d.default_for_user IS NULL, d.created_at, d.id
                FOR UPDATE OF d",
        )
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| Self::map_err("lock personal drives", e))?;
        Ok(rows
            .into_iter()
            .map(
                |(drive_id, default, root_folder_id, root_name, used_bytes)| PersonalDrive {
                    drive_id,
                    default,
                    root_folder_id,
                    root_name,
                    used_bytes,
                },
            )
            .collect())
    }

    async fn lock_successor(
        &self,
        tx: &mut PgTx<'_>,
        successor_id: Uuid,
    ) -> Result<Option<SuccessorState>, DomainError> {
        let row: Option<(Uuid, bool, bool, i64, i64)> = sqlx::query_as(
            "SELECT id, active, is_external, storage_used_bytes, storage_quota_bytes
               FROM auth.users
              WHERE id = $1
                FOR UPDATE",
        )
        .bind(successor_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| Self::map_err("lock successor", e))?;
        Ok(row.map(
            |(id, active, is_external, storage_used_bytes, storage_quota_bytes)| SuccessorState {
                id,
                active,
                is_external,
                storage_used_bytes,
                storage_quota_bytes,
            },
        ))
    }

    async fn sole_owned_shared_drives(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<Uuid>, DomainError> {
        // "Another active owner": an owner grant, not expired, held by an
        // active user other than this one — directly, or as a transitive
        // member of a group holding it. The group walk goes DOWN from the
        // one granted group (`storage.caller_group_ids` walks up from a
        // user, which would mean visiting every user of the tenant).
        sqlx::query_scalar(
            "SELECT g.resource_id
               FROM storage.role_grants g
               JOIN storage.drives d
                 ON d.id = g.resource_id AND d.tenant_id = g.tenant_id
              WHERE g.resource_type = 'drive' AND g.role = 'owner'
                AND g.subject_type = 'user' AND g.subject_id = $1
                AND d.kind = 'shared'
                AND NOT EXISTS (
                    SELECT 1
                      FROM storage.role_grants o
                     WHERE o.resource_type = 'drive' AND o.resource_id = g.resource_id
                       AND o.role = 'owner'
                       AND (o.expires_at IS NULL OR o.expires_at > NOW())
                       AND (
                            (o.subject_type = 'user' AND o.subject_id <> $1
                             AND EXISTS (SELECT 1 FROM auth.users u
                                          WHERE u.id = o.subject_id AND u.active))
                         OR (o.subject_type = 'group' AND EXISTS (
                                WITH RECURSIVE groups(id) AS (
                                    SELECT o.subject_id
                                    UNION
                                    SELECT m.member_group_id
                                      FROM auth.subject_group_members m
                                      JOIN groups ON m.group_id = groups.id
                                     WHERE m.member_group_id IS NOT NULL
                                )
                                SELECT 1
                                  FROM auth.subject_group_members m
                                  JOIN groups ON m.group_id = groups.id
                                  JOIN auth.users u ON u.id = m.member_user_id
                                 WHERE u.active AND u.id <> $1))
                       )
                )
              ORDER BY g.resource_id",
        )
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| Self::map_err("sole-owned shared drives", e))
    }

    async fn grant_owner(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        successor: Uuid,
        caller: Uuid,
        resource: DepartureResource,
        mode: GrantMode,
    ) -> Result<bool, DomainError> {
        let Some((grant_id, previous)) =
            Self::upsert_owner(tx, successor, caller, resource).await?
        else {
            return Ok(false);
        };
        if mode == GrantMode::Custody {
            let (previous_role, previous_expires_at) = match previous {
                Some((role, expires_at)) => (Some(role), expires_at),
                None => (None, None),
            };
            sqlx::query(
                "INSERT INTO storage.owner_departure_grants
                     (departed_user_id, successor_id, grant_id, resource_type, resource_id,
                      previous_role, previous_expires_at, created_by)
                 VALUES ($1, $2, $3, $4, $5, $6::storage.grant_role, $7, $8)
                 ON CONFLICT (departed_user_id, grant_id) DO NOTHING",
            )
            .bind(departed)
            .bind(successor)
            .bind(grant_id)
            .bind(resource.kind())
            .bind(resource.id())
            .bind(previous_role)
            .bind(previous_expires_at)
            .bind(caller)
            .execute(&mut **tx)
            .await
            .map_err(|e| Self::map_err("record custody", e))?;
        }
        Ok(true)
    }

    async fn release_custody(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        scope: ReleaseScope,
    ) -> Result<Vec<DepartureResource>, DomainError> {
        type Rec = (
            Uuid,
            Uuid,
            Uuid,
            String,
            Uuid,
            Option<String>,
            Option<DateTime<Utc>>,
        );
        let records: Vec<Rec> = sqlx::query_as(
            "DELETE FROM storage.owner_departure_grants
              WHERE departed_user_id = $1
                AND ($2 OR resource_type = 'folder')
             RETURNING id, grant_id, successor_id, resource_type, resource_id,
                       previous_role::text, previous_expires_at",
        )
        .bind(departed)
        .bind(scope == ReleaseScope::All)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| Self::map_err("read custody", e))?;

        // Only the grant exactly as custody left it: if someone revoked
        // it, re-scoped it or let it expire, that decision stands and
        // there is nothing to take back.
        const AS_LEFT: &str = "id = $1 AND subject_type = 'user' AND subject_id = $2
                               AND resource_type = $3 AND resource_id = $4
                               AND role = 'owner' AND expires_at IS NULL";
        let delete_sql = format!("DELETE FROM storage.role_grants WHERE {AS_LEFT}");
        let restore_sql = format!(
            "UPDATE storage.role_grants
                SET role = $5::storage.grant_role, expires_at = $6
              WHERE {AS_LEFT}"
        );

        let mut restored = Vec::new();
        for (_, grant_id, successor, kind, resource_id, previous_role, previous_expires_at) in
            records
        {
            let done = match previous_role {
                None => {
                    sqlx::query(&delete_sql)
                        .bind(grant_id)
                        .bind(successor)
                        .bind(&kind)
                        .bind(resource_id)
                        .execute(&mut **tx)
                        .await
                }
                Some(role) => {
                    sqlx::query(&restore_sql)
                        .bind(grant_id)
                        .bind(successor)
                        .bind(&kind)
                        .bind(resource_id)
                        .bind(role)
                        .bind(previous_expires_at)
                        .execute(&mut **tx)
                        .await
                }
            }
            .map_err(|e| Self::map_err("release custody", e))?;
            if done.rows_affected() > 0
                && let Some(r) = to_resource(&kind, resource_id)
            {
                restored.push(r);
            }
        }
        Ok(restored)
    }

    async fn custody_held_by(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<(Uuid, DepartureResource)>, DomainError> {
        let rows: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
            "SELECT departed_user_id, resource_type, resource_id
               FROM storage.owner_departure_grants
              WHERE successor_id = $1
              ORDER BY created_at, id",
        )
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| Self::map_err("custody held", e))?;
        Ok(rows
            .into_iter()
            .filter_map(|(departed, kind, id)| to_resource(&kind, id).map(|r| (departed, r)))
            .collect())
    }

    async fn drive_names_of(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
    ) -> Result<Vec<String>, DomainError> {
        sqlx::query_scalar(
            "SELECT DISTINCT f.name
               FROM storage.role_grants g
               JOIN storage.drives d
                 ON d.id = g.resource_id AND d.tenant_id = g.tenant_id
               JOIN storage.folders f
                 ON f.id = d.root_folder_id AND f.tenant_id = d.tenant_id
              WHERE g.resource_type = 'drive'
                AND g.subject_type = 'user' AND g.subject_id = $1",
        )
        .bind(user_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| Self::map_err("drive names", e))
    }

    async fn remove_if_empty(
        &self,
        tx: &mut PgTx<'_>,
        owner: Uuid,
        drive: &PersonalDrive,
    ) -> Result<bool, DomainError> {
        // The test IS the delete's WHERE clause: one statement, on a
        // drive row this transaction already holds `FOR UPDATE`. A file
        // or folder insert or move into the drive takes `FOR KEY SHARE`
        // on that row (their `drive_id` foreign keys), so it waits for
        // the departure and then fails on the missing drive. One that
        // got in before the lock was committed before the lock was
        // granted, and this statement (READ COMMITTED: a fresh snapshot
        // per statement) sees it and leaves the drive alone. Nothing
        // can therefore be cascaded away below.
        //
        // Grants and links count as use: a colleague with a grant on the
        // root, or a public (upload) link to it, keeps them. A grant
        // created meanwhile on the root goes with the folder
        // (`trg_cleanup_role_grants_folder`), and its link with the
        // grant (`cleanup_share_on_last_role_grant_delete`), so no link
        // is left pointing at nothing. Each probe is an index lookup.
        let root: Option<Uuid> = sqlx::query_scalar(
            "DELETE FROM storage.drives d
              WHERE d.id = $1
                AND NOT EXISTS (SELECT 1 FROM storage.files f WHERE f.drive_id = d.id)
                AND NOT EXISTS (SELECT 1 FROM storage.folders f
                                 WHERE f.drive_id = d.id AND f.id <> d.root_folder_id)
                AND NOT EXISTS (SELECT 1 FROM storage.role_grants g
                                 WHERE ((g.resource_type = 'drive' AND g.resource_id = d.id)
                                     OR (g.resource_type = 'folder'
                                         AND g.resource_id = d.root_folder_id))
                                   AND NOT (g.subject_type = 'user' AND g.subject_id = $2))
                AND NOT EXISTS (SELECT 1 FROM storage.shares s
                                 WHERE s.item_type = 'folder'
                                   AND s.item_id = d.root_folder_id::text)
             RETURNING d.root_folder_id",
        )
        .bind(drive.drive_id)
        .bind(owner)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| Self::map_err("remove empty drive", e))?;
        let Some(root) = root else {
            return Ok(false);
        };
        // The rest of `DrivePgRepository::delete_atomic`, in this
        // transaction: grants on the drive (drives have no cleanup
        // trigger), and the root folder (normally gone already through
        // `folders.drive_id ON DELETE CASCADE`; its grants go with it).
        sqlx::query(
            "DELETE FROM storage.role_grants
              WHERE resource_type = 'drive' AND resource_id = $1",
        )
        .bind(drive.drive_id)
        .execute(&mut **tx)
        .await
        .map_err(|e| Self::map_err("remove empty drive grants", e))?;
        sqlx::query("DELETE FROM storage.folders WHERE id = $1")
            .bind(root)
            .execute(&mut **tx)
            .await
            .map_err(|e| Self::map_err("remove empty drive root", e))?;
        Ok(true)
    }

    async fn transfer_drive(
        &self,
        tx: &mut PgTx<'_>,
        departed: Uuid,
        successor: Uuid,
        caller: Uuid,
        drive: &PersonalDrive,
        new_name: &str,
    ) -> Result<(), DomainError> {
        // 1. No longer anyone's default drive. This is what keeps it out
        //    of the `default_for_user` ON DELETE CASCADE when the user row
        //    goes.
        sqlx::query("UPDATE storage.drives SET default_for_user = NULL WHERE id = $1")
            .bind(drive.drive_id)
            .execute(&mut **tx)
            .await
            .map_err(|e| Self::map_err("release default drive", e))?;

        // 2. Ownership: the departed user's owner grant goes (the user
        //    delete would remove it anyway; "transfer now" must), the
        //    successor's is created. Every other grant on the drive and
        //    on anything in it stays as it is.
        sqlx::query(
            "DELETE FROM storage.role_grants
              WHERE resource_type = 'drive' AND resource_id = $1
                AND subject_type = 'user' AND subject_id = $2",
        )
        .bind(drive.drive_id)
        .bind(departed)
        .execute(&mut **tx)
        .await
        .map_err(|e| Self::map_err("drop departed owner", e))?;
        Self::upsert_owner(
            tx,
            successor,
            caller,
            DepartureResource::Drive(drive.drive_id),
        )
        .await?;

        // 3. The bytes follow the drive between the two personal
        //    envelopes (`storage.drives.used_bytes` already counts files
        //    and versions). The tenant's total does not change.
        sqlx::query(
            "UPDATE auth.users
                SET storage_used_bytes = GREATEST(0, storage_used_bytes - $2)
              WHERE id = $1",
        )
        .bind(departed)
        .bind(drive.used_bytes)
        .execute(&mut **tx)
        .await
        .map_err(|e| Self::map_err("release bytes", e))?;
        sqlx::query(
            "UPDATE auth.users
                SET storage_used_bytes = storage_used_bytes + $2
              WHERE id = $1",
        )
        .bind(successor)
        .bind(drive.used_bytes)
        .execute(&mut **tx)
        .await
        .map_err(|e| Self::map_err("charge bytes", e))?;

        // 4. The root keeps its id and is renamed in place; the path
        //    triggers re-derive the subtree's paths (ids are untouched).
        //    A drive handed over a second time usually keeps its name.
        sqlx::query(
            "UPDATE storage.folders
                SET name = $2, updated_at = NOW(), updated_by = $3
              WHERE id = $1 AND name IS DISTINCT FROM $2",
        )
        .bind(drive.root_folder_id)
        .bind(new_name)
        .bind(caller)
        .execute(&mut **tx)
        .await
        .map_err(|e| Self::map_err("rename root", e))?;

        // 5. Public links into the drive keep working (a link does not
        //    depend on its creator) and are now managed by the drive's
        //    owner, who can list and revoke them. `item_id` is TEXT; the
        //    guarded cast keeps the lookups on the primary keys.
        sqlx::query(
            "WITH mine AS (
                 SELECT s.id, s.item_type,
                        CASE WHEN s.item_id ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                             THEN s.item_id::uuid END AS item_uuid
                   FROM storage.shares s
                  WHERE s.created_by = $2
             )
             UPDATE storage.shares s
                SET created_by = $3
               FROM mine
              WHERE s.id = mine.id
                AND (   (mine.item_type = 'folder' AND EXISTS (
                            SELECT 1 FROM storage.folders f
                             WHERE f.id = mine.item_uuid AND f.drive_id = $1))
                     OR (mine.item_type = 'file' AND EXISTS (
                            SELECT 1 FROM storage.files f
                             WHERE f.id = mine.item_uuid AND f.drive_id = $1)))",
        )
        .bind(drive.drive_id)
        .bind(departed)
        .bind(successor)
        .execute(&mut **tx)
        .await
        .map_err(|e| Self::map_err("re-own links", e))?;

        Ok(())
    }

    async fn set_active(
        &self,
        tx: &mut PgTx<'_>,
        user_id: Uuid,
        active: bool,
    ) -> Result<(), DomainError> {
        let done =
            sqlx::query("UPDATE auth.users SET active = $2, updated_at = NOW() WHERE id = $1")
                .bind(user_id)
                .bind(active)
                .execute(&mut **tx)
                .await
                .map_err(|e| Self::map_err("set active", e))?;
        if done.rows_affected() == 0 {
            return Err(DomainError::not_found("User", user_id.to_string()));
        }
        Ok(())
    }

    async fn invalidate(&self, changes: &DepartureChanges) {
        for drive_id in &changes.drives {
            self.authorization
                .invalidate_drive_role_cache_for_drive(*drive_id)
                .await;
        }
        if changes.folder_grants {
            self.authorization
                .invalidate_cascade_grant_cache_all()
                .await;
        }
        for user_id in &changes.users {
            self.authorization
                .invalidate_drive_role_cache_for_subject(Subject::User(*user_id))
                .await;
            self.drives.invalidate_readable_for_user(*user_id).await;
        }
        if !changes.drives.is_empty() {
            // A handed-over drive was renamed and is nobody's default any
            // more: every member's drive list, and the departed user's
            // default-drive binding, are stale.
            self.drives.invalidate_readable_all();
            self.drives.invalidate_default_drive_all();
        }
    }
}

#[cfg(feature = "integration_tests")]
// Same as every other `integration_tests` module in this repo: with the
// feature on, CI's `cargo test --tests` builds the lib as a plain
// dependency of the `tests/` binaries, where the fixture helpers below
// look unused and `-D warnings` would fail the build.
#[allow(dead_code, unused_imports)]
mod integration_tests {
    //! Owner departure against a real database: custody on deactivation
    //! and its exact reversal, the delete-time handover that keeps the
    //! drive out of the user row's cascade, the quota refusal that
    //! changes nothing, custody passing on from a departing custodian,
    //! and the removal of completely empty drives at delete (and of
    //! nothing else).
    //!
    //! Fixtures are per test (own users, own drives, own cleanup), and
    //! every assertion reads back rows this test owns: these modules run
    //! concurrently against one Postgres (AGENTS.md § DB integration tests
    //! share one database).
    use super::*;
    use crate::application::services::owner_departure_service::{Handover, OwnerDepartureService};
    use crate::common::errors::ErrorKind;
    use crate::domain::entities::user::User;
    use crate::domain::repositories::drive_repository::DriveRepository;
    use crate::domain::repositories::user_repository::UserRepository;
    use crate::infrastructure::repositories::pg::UserPgRepository;
    use crate::integration_test_support::test_db_url;
    use sqlx::postgres::PgPoolOptions;

    struct Fx {
        pool: Arc<PgPool>,
        drives: Arc<DrivePgRepository>,
        users: UserPgRepository,
        service: OwnerDepartureService,
        created_users: Vec<Uuid>,
        created_drives: Vec<Uuid>,
        created_groups: Vec<Uuid>,
        created_blobs: Vec<String>,
        created_shares: Vec<Uuid>,
    }

    impl Fx {
        async fn new() -> Self {
            let pool = Arc::new(
                PgPoolOptions::new()
                    .max_connections(4)
                    .connect(&test_db_url())
                    .await
                    .expect("connect to integration-test PostgreSQL"),
            );
            let drives = Arc::new(DrivePgRepository::new(pool.clone()));
            let repo = OwnerDeparturePgRepository::new(
                pool.clone(),
                Arc::new(PgAclEngine::new_stub()),
                drives.clone(),
            );
            Self {
                users: UserPgRepository::new(pool.clone()),
                service: OwnerDepartureService::new(Arc::new(repo)),
                pool,
                drives,
                created_users: Vec::new(),
                created_drives: Vec::new(),
                created_groups: Vec::new(),
                created_blobs: Vec::new(),
                created_shares: Vec::new(),
            }
        }

        async fn user(&mut self, quota: i64, used: i64) -> Uuid {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO auth.users (
                     id, username, email, password_hash, role,
                     storage_quota_bytes, storage_used_bytes,
                     created_at, updated_at, last_login_at, active,
                     federation_issuer, is_external
                 ) VALUES (
                     $1, $2, $3, NULL, 'user'::auth.userrole,
                     $4, $5, now(), now(), NULL, TRUE, NULL, FALSE
                 )",
            )
            .bind(id)
            .bind(format!("odtest-{}", &id.to_string()[..8]))
            .bind(format!("odtest-{id}@example.test"))
            .bind(quota)
            .bind(used)
            .execute(self.pool.as_ref())
            .await
            .expect("seed user");
            self.created_users.push(id);
            id
        }

        async fn load(&self, id: Uuid) -> User {
            UserRepository::get_user_by_id(&self.users, id)
                .await
                .expect("load user")
        }

        /// A personal drive charging `used` bytes, with one subfolder.
        async fn personal_drive(&mut self, owner: Uuid, used: i64) -> (Uuid, Uuid, Uuid) {
            let d = self
                .drives
                .create_personal_drive_atomic(owner, None)
                .await
                .expect("personal drive");
            self.created_drives.push(d.drive.id);
            sqlx::query("UPDATE storage.drives SET used_bytes = $2 WHERE id = $1")
                .bind(d.drive.id)
                .bind(used)
                .execute(self.pool.as_ref())
                .await
                .unwrap();
            sqlx::query("UPDATE auth.users SET storage_used_bytes = $2 WHERE id = $1")
                .bind(owner)
                .bind(used)
                .execute(self.pool.as_ref())
                .await
                .unwrap();
            let sub: Uuid = sqlx::query_scalar(
                "INSERT INTO storage.folders (name, parent_id, drive_id, created_by)
                 VALUES ('Docs', $1, $2, $3) RETURNING id",
            )
            .bind(d.drive.root_folder_id)
            .bind(d.drive.id)
            .bind(owner)
            .fetch_one(self.pool.as_ref())
            .await
            .expect("subfolder");
            (d.drive.id, d.drive.root_folder_id, sub)
        }

        async fn shared_drive(&mut self, owner: Uuid, granted_by: Uuid) -> Uuid {
            let d = self
                .drives
                .create_shared_drive_atomic(
                    &format!("odtest-shared-{}", &Uuid::new_v4().to_string()[..8]),
                    Subject::User(owner),
                    None,
                    granted_by,
                )
                .await
                .expect("shared drive");
            self.created_drives.push(d.drive.id);
            d.drive.id
        }

        /// A personal drive with nothing in it but its root, as every
        /// user gets one. Returns `(drive, root)`.
        async fn empty_personal_drive(&mut self, owner: Uuid) -> (Uuid, Uuid) {
            let d = self
                .drives
                .create_personal_drive_atomic(owner, None)
                .await
                .expect("personal drive");
            self.created_drives.push(d.drive.id);
            (d.drive.id, d.drive.root_folder_id)
        }

        /// `bytes` charged to `drive` and to its owner's envelope, the way
        /// the usage deltas charge a write.
        async fn charge(&self, drive: Uuid, owner: Uuid, bytes: i64) {
            sqlx::query("UPDATE storage.drives SET used_bytes = used_bytes + $2 WHERE id = $1")
                .bind(drive)
                .bind(bytes)
                .execute(self.pool.as_ref())
                .await
                .unwrap();
            sqlx::query(
                "UPDATE auth.users SET storage_used_bytes = storage_used_bytes + $2 WHERE id = $1",
            )
            .bind(owner)
            .bind(bytes)
            .execute(self.pool.as_ref())
            .await
            .unwrap();
        }

        /// A blob row of `size` bytes, with references for whatever this
        /// test points at it. Returns its hash.
        async fn blob(&mut self, size: i64) -> String {
            let hash = blake3::hash(Uuid::new_v4().as_bytes()).to_hex().to_string();
            sqlx::query("INSERT INTO storage.blobs (hash, size, ref_count) VALUES ($1, $2, 1)")
                .bind(&hash)
                .bind(size)
                .execute(self.pool.as_ref())
                .await
                .expect("blob");
            self.created_blobs.push(hash.clone());
            hash
        }

        /// A file of `size` bytes in `folder`, in the trash when
        /// `trashed`. Returns `(file, blob hash)`.
        async fn file(
            &mut self,
            drive: Uuid,
            folder: Uuid,
            size: i64,
            trashed: bool,
        ) -> (Uuid, String) {
            let hash = self.blob(size).await;
            let file: Uuid = sqlx::query_scalar(
                "INSERT INTO storage.files
                     (name, folder_id, blob_hash, size, drive_id,
                      is_trashed, trashed_at, original_folder_id)
                 VALUES ('odtest.txt', $1, $2, $3, $4,
                         $5, CASE WHEN $5 THEN now() END, CASE WHEN $5 THEN $1 END)
                 RETURNING id",
            )
            .bind(folder)
            .bind(&hash)
            .bind(size)
            .bind(drive)
            .bind(trashed)
            .fetch_one(self.pool.as_ref())
            .await
            .expect("file");
            (file, hash)
        }

        /// A version of `file`: earlier content of `size` bytes.
        async fn version(&mut self, file: Uuid, size: i64) -> Uuid {
            let hash = self.blob(size).await;
            sqlx::query_scalar(
                "INSERT INTO storage.file_versions
                     (file_id, blob_hash, size, mime_type, content_modified_at, superseded_at)
                 VALUES ($1, $2, $3, 'text/plain', now() - interval '1 hour', now())
                 RETURNING id",
            )
            .bind(file)
            .bind(&hash)
            .bind(size)
            .fetch_one(self.pool.as_ref())
            .await
            .expect("version")
        }

        /// A public link to `folder`, created by `by`.
        async fn link(&mut self, folder: Uuid, by: Uuid) -> Uuid {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO storage.shares (item_id, item_name, item_type, token, created_at, created_by)
                 VALUES ($1, 'root', 'folder', $2, 0, $3) RETURNING id",
            )
            .bind(folder.to_string())
            .bind(Uuid::new_v4().to_string())
            .bind(by)
            .fetch_one(self.pool.as_ref())
            .await
            .expect("link");
            self.created_shares.push(id);
            id
        }

        async fn exists(&self, table: &str, id: Uuid) -> bool {
            sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM {table} WHERE id = $1)"
            ))
            .bind(id)
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap()
        }

        /// Grants on any of `resources`, whoever holds them.
        async fn grants_on(&self, resources: &[Uuid]) -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM storage.role_grants WHERE resource_id = ANY($1)",
            )
            .bind(resources)
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap()
        }

        /// Wait until some session is blocked by the backend `pid`: the
        /// departure has reached a lock another transaction holds.
        async fn wait_until_blocked_by(&self, pid: i32) {
            for _ in 0..200 {
                let blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity a
                                     WHERE $1 = ANY (pg_blocking_pids(a.pid)))",
                )
                .bind(pid)
                .fetch_one(self.pool.as_ref())
                .await
                .unwrap();
                if blocked {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("nothing waited on backend {pid} within 10 s");
        }

        async fn grant(
            &self,
            subject_type: &str,
            subject: Uuid,
            kind: &str,
            resource: Uuid,
            role: &str,
        ) {
            sqlx::query(
                "INSERT INTO storage.role_grants
                     (subject_type, subject_id, resource_type, resource_id, role, granted_by, expires_at)
                 VALUES ($1, $2, $3, $4, $5::storage.grant_role, $2,
                         CASE WHEN $5 = 'viewer' THEN now() + interval '30 days' END)",
            )
            .bind(subject_type)
            .bind(subject)
            .bind(kind)
            .bind(resource)
            .bind(role)
            .execute(self.pool.as_ref())
            .await
            .expect("grant");
        }

        async fn group_with(&mut self, member: Uuid) -> Uuid {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO auth.subject_groups (name) VALUES ($1) RETURNING id",
            )
            .bind(format!(
                "rust-test-departure-{}",
                &Uuid::new_v4().to_string()[..8]
            ))
            .fetch_one(self.pool.as_ref())
            .await
            .expect("group");
            sqlx::query(
                "INSERT INTO auth.subject_group_members (group_id, member_user_id) VALUES ($1, $2)",
            )
            .bind(id)
            .bind(member)
            .execute(self.pool.as_ref())
            .await
            .expect("member");
            self.created_groups.push(id);
            id
        }

        /// `(role, expires_at IS NOT NULL)` of `subject`'s grant, if any.
        async fn role_of(
            &self,
            subject: Uuid,
            kind: &str,
            resource: Uuid,
        ) -> Option<(String, bool)> {
            sqlx::query_as(
                "SELECT role::text, expires_at IS NOT NULL FROM storage.role_grants
                  WHERE subject_type = 'user' AND subject_id = $1
                    AND resource_type = $2 AND resource_id = $3",
            )
            .bind(subject)
            .bind(kind)
            .bind(resource)
            .fetch_optional(self.pool.as_ref())
            .await
            .unwrap()
        }

        async fn used(&self, user: Uuid) -> i64 {
            sqlx::query_scalar("SELECT storage_used_bytes FROM auth.users WHERE id = $1")
                .bind(user)
                .fetch_one(self.pool.as_ref())
                .await
                .unwrap()
        }

        async fn records_of(&self, departed: Uuid) -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM storage.owner_departure_grants WHERE departed_user_id = $1",
            )
            .bind(departed)
            .fetch_one(self.pool.as_ref())
            .await
            .unwrap()
        }

        /// Delete the way `AuthApplicationService::delete_user_admin`
        /// does: handover, then the user row, in one transaction.
        async fn delete_user(
            &self,
            departed: Uuid,
            successor: Uuid,
            caller: Uuid,
        ) -> Result<Handover, DomainError> {
            let user = self.load(departed).await;
            let mut tx = self.pool.begin().await.unwrap();
            let handover = self
                .service
                .hand_over_on_delete(&mut tx, &user, successor, caller)
                .await?;
            sqlx::query("DELETE FROM auth.users WHERE id = $1")
                .bind(departed)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            self.service.finish(&handover).await;
            Ok(handover)
        }

        async fn cleanup(self) {
            for s in &self.created_shares {
                let _ = sqlx::query("DELETE FROM storage.shares WHERE id = $1")
                    .bind(s)
                    .execute(self.pool.as_ref())
                    .await;
            }
            for d in &self.created_drives {
                let _ = sqlx::query("DELETE FROM storage.role_grants WHERE resource_type = 'drive' AND resource_id = $1")
                    .bind(d)
                    .execute(self.pool.as_ref())
                    .await;
                let _ = sqlx::query("DELETE FROM storage.drives WHERE id = $1")
                    .bind(d)
                    .execute(self.pool.as_ref())
                    .await;
            }
            for g in &self.created_groups {
                let _ = sqlx::query("DELETE FROM storage.role_grants WHERE subject_type = 'group' AND subject_id = $1")
                    .bind(g)
                    .execute(self.pool.as_ref())
                    .await;
                let _ = sqlx::query("DELETE FROM auth.subject_groups WHERE id = $1")
                    .bind(g)
                    .execute(self.pool.as_ref())
                    .await;
            }
            for u in &self.created_users {
                let _ = sqlx::query("DELETE FROM auth.users WHERE id = $1")
                    .bind(u)
                    .execute(self.pool.as_ref())
                    .await;
            }
            // Last: the files and versions pointing at these went with
            // their drives above.
            for b in &self.created_blobs {
                let _ = sqlx::query("DELETE FROM storage.blobs WHERE hash = $1")
                    .bind(b)
                    .execute(self.pool.as_ref())
                    .await;
            }
        }
    }

    /// Deactivation gives custody and moves nothing; reactivation takes
    /// back exactly what custody gave — including putting an upgraded
    /// grant back to its old role and expiry.
    #[tokio::test]
    async fn custody_on_deactivation_is_undone_exactly_by_reactivation() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(10_000, 100).await;
        let colleague = fx.user(0, 0).await;
        let (drive, root, _) = fx.personal_drive(departed, 1_000).await;
        // The successor could already view the departed user's files,
        // for 30 days.
        fx.grant("user", successor, "folder", root, "viewer").await;
        // Alone: custody. Co-owned by an active user, or by a group with
        // an active member: not.
        let alone = fx.shared_drive(departed, caller).await;
        let co_owned = fx.shared_drive(departed, caller).await;
        fx.grant("user", colleague, "drive", co_owned, "owner")
            .await;
        let group_owned = fx.shared_drive(departed, caller).await;
        let group = fx.group_with(colleague).await;
        fx.grant("group", group, "drive", group_owned, "owner")
            .await;

        let user = fx.load(departed).await;
        fx.service
            .set_active(caller, &user, false, Some(successor))
            .await
            .expect("deactivate");

        assert!(!fx.load(departed).await.is_active());
        assert_eq!(
            fx.role_of(successor, "folder", root).await,
            Some(("owner".into(), false)),
            "custody is owner access to the personal files, without expiry"
        );
        assert_eq!(
            fx.role_of(successor, "drive", alone).await,
            Some(("owner".into(), false))
        );
        assert_eq!(fx.role_of(successor, "drive", co_owned).await, None);
        assert_eq!(fx.role_of(successor, "drive", group_owned).await, None);
        assert_eq!(fx.records_of(departed).await, 2);
        // Nothing moved.
        let still: Option<Uuid> =
            sqlx::query_scalar("SELECT default_for_user FROM storage.drives WHERE id = $1")
                .bind(drive)
                .fetch_one(fx.pool.as_ref())
                .await
                .unwrap();
        assert_eq!(still, Some(departed));
        assert_eq!(fx.used(successor).await, 100);
        assert_eq!(fx.role_of(successor, "drive", drive).await, None);

        let user = fx.load(departed).await;
        fx.service
            .set_active(caller, &user, true, None)
            .await
            .expect("reactivate");

        assert!(fx.load(departed).await.is_active());
        assert_eq!(
            fx.role_of(successor, "folder", root).await,
            Some(("viewer".into(), true)),
            "the upgraded grant is back to viewer, with its expiry"
        );
        assert_eq!(fx.role_of(successor, "drive", alone).await, None);
        assert_eq!(fx.records_of(departed).await, 0);
        assert_eq!(
            fx.role_of(departed, "drive", alone).await,
            Some(("owner".into(), false))
        );

        fx.cleanup().await;
    }

    /// A grant someone changed during custody is theirs: reactivation
    /// leaves it alone.
    #[tokio::test]
    async fn reactivation_leaves_a_grant_changed_meanwhile_alone() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (_, root, _) = fx.personal_drive(departed, 0).await;

        let user = fx.load(departed).await;
        fx.service
            .set_active(caller, &user, false, Some(successor))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE storage.role_grants SET role = 'editor'
              WHERE subject_type = 'user' AND subject_id = $1
                AND resource_type = 'folder' AND resource_id = $2",
        )
        .bind(successor)
        .bind(root)
        .execute(fx.pool.as_ref())
        .await
        .unwrap();
        let user = fx.load(departed).await;
        fx.service
            .set_active(caller, &user, true, None)
            .await
            .unwrap();

        assert_eq!(
            fx.role_of(successor, "folder", root).await,
            Some(("editor".into(), false))
        );
        assert_eq!(fx.records_of(departed).await, 0);
        fx.cleanup().await;
    }

    /// Deleting a user deletes no files: the personal drive survives the
    /// user row's cascade as an extra drive of the successor — same ids,
    /// renamed root, links re-owned, bytes moved — and custody given at
    /// deactivation to someone else is superseded.
    #[tokio::test]
    async fn deletion_hands_the_personal_drive_over_whole() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let custodian = fx.user(0, 0).await;
        let successor = fx.user(10_000, 500).await;
        let (drive, root, sub) = fx.personal_drive(departed, 1_000).await;
        let alone = fx.shared_drive(departed, caller).await;
        let share_id: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.shares (item_id, item_name, item_type, token, created_at, created_by)
             VALUES ($1, 'Docs', 'folder', $2, 0, $3) RETURNING id",
        )
        .bind(sub.to_string())
        .bind(Uuid::new_v4().to_string())
        .bind(departed)
        .fetch_one(fx.pool.as_ref())
        .await
        .expect("share");

        // Deactivated first, custody with someone else.
        let user = fx.load(departed).await;
        fx.service
            .set_active(caller, &user, false, Some(custodian))
            .await
            .unwrap();
        assert_eq!(
            fx.role_of(custodian, "folder", root).await,
            Some(("owner".into(), false))
        );

        fx.delete_user(departed, successor, caller)
            .await
            .expect("delete");

        let row: (Option<Uuid>, String, i64) = sqlx::query_as(
            "SELECT d.default_for_user, f.name, d.used_bytes
               FROM storage.drives d JOIN storage.folders f ON f.id = d.root_folder_id
              WHERE d.id = $1",
        )
        .bind(drive)
        .fetch_one(fx.pool.as_ref())
        .await
        .expect("the drive survived the user delete");
        let expected_name = format!("odtest-{}'s files", &departed.to_string()[..8]);
        assert_eq!(row, (None, expected_name.clone(), 1_000));
        let sub_path: String = sqlx::query_scalar("SELECT path FROM storage.folders WHERE id = $1")
            .bind(sub)
            .fetch_one(fx.pool.as_ref())
            .await
            .expect("the subfolder survived with its id");
        assert!(
            sub_path.starts_with(&expected_name),
            "path re-derived: {sub_path}"
        );
        assert_eq!(
            fx.role_of(successor, "drive", drive).await,
            Some(("owner".into(), false))
        );
        assert_eq!(
            fx.used(successor).await,
            1_500,
            "bytes moved to the successor"
        );
        assert_eq!(
            fx.role_of(custodian, "folder", root).await,
            None,
            "custody is superseded by the handover"
        );
        // The shared drive's custody became the custodian's for good.
        assert_eq!(
            fx.role_of(custodian, "drive", alone).await,
            Some(("owner".into(), false))
        );
        let link_owner: Uuid =
            sqlx::query_scalar("SELECT created_by FROM storage.shares WHERE id = $1")
                .bind(share_id)
                .fetch_one(fx.pool.as_ref())
                .await
                .expect("the link survived");
        assert_eq!(link_owner, successor);

        sqlx::query("DELETE FROM storage.shares WHERE id = $1")
            .bind(share_id)
            .execute(fx.pool.as_ref())
            .await
            .unwrap();
        fx.cleanup().await;
    }

    /// Deleting an active user whose shared drive has no other owner
    /// makes the successor its owner.
    #[tokio::test]
    async fn deletion_gives_sole_owned_shared_drives_to_the_successor() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let alone = fx.shared_drive(departed, caller).await;

        fx.delete_user(departed, successor, caller).await.unwrap();

        assert_eq!(
            fx.role_of(successor, "drive", alone).await,
            Some(("owner".into(), false))
        );
        fx.cleanup().await;
    }

    /// The successor's quota must hold the drive, or nothing changes.
    #[tokio::test]
    async fn a_successor_without_room_refuses_the_delete_and_nothing_changes() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(1_200, 500).await;
        let (drive, _, _) = fx.personal_drive(departed, 1_000).await;

        let err = fx
            .delete_user(departed, successor, caller)
            .await
            .expect_err("700 bytes free cannot take 1000");
        assert_eq!(err.kind, ErrorKind::QuotaExceeded);

        let row: (Option<Uuid>, String) = sqlx::query_as(
            "SELECT d.default_for_user, f.name FROM storage.drives d
               JOIN storage.folders f ON f.id = d.root_folder_id WHERE d.id = $1",
        )
        .bind(drive)
        .fetch_one(fx.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(row.0, Some(departed));
        assert_ne!(
            row.1,
            format!("odtest-{}'s files", &departed.to_string()[..8])
        );
        assert_eq!(fx.used(successor).await, 500);
        assert_eq!(fx.used(departed).await, 1_000);
        assert!(
            fx.load(departed).await.is_active(),
            "the user is still there"
        );
        fx.cleanup().await;
    }

    /// A transfer is for a deactivated user; it hands the drive over and
    /// keeps the account.
    #[tokio::test]
    async fn transfer_now_needs_a_deactivated_user_and_keeps_the_account() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (drive, _, _) = fx.personal_drive(departed, 300).await;

        let active = fx.load(departed).await;
        let err = fx
            .service
            .transfer_now(caller, &active, Some(successor))
            .await
            .expect_err("active users keep their drive");
        assert_eq!(err.kind, ErrorKind::Conflict);

        fx.service
            .set_active(caller, &active, false, Some(successor))
            .await
            .unwrap();
        let inactive = fx.load(departed).await;
        let handover = fx
            .service
            .transfer_now(caller, &inactive, Some(successor))
            .await
            .expect("transfer");
        let moved: Vec<Uuid> = handover.drives.iter().map(|d| d.drive_id).collect();
        assert_eq!(moved, vec![drive]);
        assert_eq!(fx.used(departed).await, 0);
        assert_eq!(fx.used(successor).await, 300);
        assert_eq!(
            fx.role_of(departed, "drive", drive).await,
            None,
            "the drive is no longer the departed user's"
        );
        assert_eq!(
            fx.role_of(successor, "drive", drive).await,
            Some(("owner".into(), false))
        );
        // No custody left on the root: the successor owns the drive.
        assert_eq!(fx.records_of(departed).await, 0);
        fx.cleanup().await;
    }

    /// When a custodian departs, their successor takes the custody over,
    /// still recorded against the user it belongs to.
    #[tokio::test]
    async fn custody_passes_on_when_the_custodian_departs() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let first = fx.user(0, 0).await;
        let custodian = fx.user(0, 0).await;
        let next = fx.user(0, 0).await;
        let (_, root, _) = fx.personal_drive(first, 0).await;

        let user = fx.load(first).await;
        fx.service
            .set_active(caller, &user, false, Some(custodian))
            .await
            .unwrap();
        fx.delete_user(custodian, next, caller).await.unwrap();

        assert_eq!(
            fx.role_of(next, "folder", root).await,
            Some(("owner".into(), false))
        );
        assert_eq!(fx.records_of(first).await, 1);

        let user = fx.load(first).await;
        fx.service
            .set_active(caller, &user, true, None)
            .await
            .unwrap();
        assert_eq!(fx.role_of(next, "folder", root).await, None);
        fx.cleanup().await;
    }

    /// A drive handed over once moves on when its new owner departs in
    /// turn — custody on deactivation, ownership on delete — under its
    /// own name, and the quota check counts every drive. Without this the
    /// second departure left it with no owner at all.
    #[tokio::test]
    async fn a_handed_over_drive_moves_on_when_its_new_owner_departs() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let first = fx.user(0, 0).await;
        let middle = fx.user(0, 0).await;
        let last = fx.user(1_100, 0).await;
        let (first_drive, first_root, _) = fx.personal_drive(first, 1_000).await;
        let (middle_drive, middle_root, _) = fx.personal_drive(middle, 200).await;
        fx.delete_user(first, middle, caller).await.unwrap();
        assert_eq!(fx.used(middle).await, 1_200);

        // Deactivation: custody on both roots, recorded, taken back.
        let user = fx.load(middle).await;
        fx.service
            .set_active(caller, &user, false, Some(last))
            .await
            .unwrap();
        for root in [first_root, middle_root] {
            assert_eq!(
                fx.role_of(last, "folder", root).await,
                Some(("owner".into(), false))
            );
        }
        assert_eq!(fx.records_of(middle).await, 2);
        let user = fx.load(middle).await;
        fx.service
            .set_active(caller, &user, true, None)
            .await
            .unwrap();
        assert_eq!(fx.role_of(last, "folder", first_root).await, None);

        // 1 100 free cannot take 1 000 + 200: refused, nothing moved.
        let err = fx
            .delete_user(middle, last, caller)
            .await
            .expect_err("both drives count");
        assert_eq!(err.kind, ErrorKind::QuotaExceeded);
        assert_eq!(
            fx.role_of(middle, "drive", first_drive).await,
            Some(("owner".into(), false))
        );

        sqlx::query("UPDATE auth.users SET storage_quota_bytes = 0 WHERE id = $1")
            .bind(last)
            .execute(fx.pool.as_ref())
            .await
            .unwrap();
        fx.delete_user(middle, last, caller).await.unwrap();

        let name_of = |drive: Uuid| {
            let pool = fx.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT f.name FROM storage.drives d
                       JOIN storage.folders f ON f.id = d.root_folder_id WHERE d.id = $1",
                )
                .bind(drive)
                .fetch_one(pool.as_ref())
                .await
                .expect("the drive survived")
            }
        };
        assert_eq!(
            name_of(first_drive).await,
            format!("odtest-{}'s files", &first.to_string()[..8]),
            "a drive handed over again keeps its name"
        );
        assert_eq!(
            name_of(middle_drive).await,
            format!("odtest-{}'s files", &middle.to_string()[..8])
        );
        for drive in [first_drive, middle_drive] {
            assert_eq!(
                fx.role_of(last, "drive", drive).await,
                Some(("owner".into(), false))
            );
        }
        assert_eq!(fx.used(last).await, 1_200);
        fx.cleanup().await;
    }

    /// Successor rules hold against real rows: an inactive successor is
    /// refused before anything is written.
    #[tokio::test]
    async fn an_inactive_successor_is_refused() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (_, root, _) = fx.personal_drive(departed, 0).await;
        sqlx::query("UPDATE auth.users SET active = false WHERE id = $1")
            .bind(successor)
            .execute(fx.pool.as_ref())
            .await
            .unwrap();

        let user = fx.load(departed).await;
        let err = fx
            .service
            .set_active(caller, &user, false, Some(successor))
            .await
            .expect_err("inactive successor");
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(fx.load(departed).await.is_active(), "not deactivated");
        assert_eq!(fx.role_of(successor, "folder", root).await, None);
        fx.cleanup().await;
    }

    // ── Empty drives (confirmed by the project owner, 2026-12-06) ────
    //
    // Before this, every delete handed the user's drives over whole,
    // empty ones included: the API suite's admin ended a run holding 111
    // empty "<user>'s files". Now a COMPLETELY empty personal drive is
    // removed at delete instead. The risk runs one way only: a drive
    // removed that was not empty would cascade its files away, so most
    // of the pins below are drives that must NOT be removed, one per
    // thing the emptiness test must see. In particular the drive-delete
    // rule's own `DriveRepository::is_empty` ignores the trash, and
    // reusing it here would delete a user's trashed files.

    /// A drive with nothing in it is removed, not handed over: the
    /// user's own (default) drive and one handed to them earlier and
    /// since emptied. Custody given at deactivation is no use of a
    /// drive. Nothing is left behind: no drive or root row, no grant.
    #[tokio::test]
    async fn an_empty_personal_drive_is_removed_at_delete_not_handed_over() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let earlier = fx.user(0, 0).await;
        let successor = fx.user(10_000, 100).await;
        // Handed to the departed user when `earlier` left (its "Docs"
        // folder made it worth handing over), emptied since.
        let (handed, handed_root, handed_docs) = fx.personal_drive(earlier, 0).await;
        fx.delete_user(earlier, departed, caller).await.unwrap();
        sqlx::query("DELETE FROM storage.folders WHERE id = $1")
            .bind(handed_docs)
            .execute(fx.pool.as_ref())
            .await
            .unwrap();
        let (own, own_root) = fx.empty_personal_drive(departed).await;
        let user = fx.load(departed).await;
        fx.service
            .set_active(caller, &user, false, Some(successor))
            .await
            .unwrap();
        assert_eq!(
            fx.role_of(successor, "folder", own_root).await,
            Some(("owner".into(), false)),
            "custody on the root before the delete"
        );

        let handover = fx
            .delete_user(departed, successor, caller)
            .await
            .expect("delete");

        assert!(handover.drives.is_empty(), "nothing handed over");
        let removed: Vec<Uuid> = handover.removed_drives.iter().map(|d| d.drive_id).collect();
        assert_eq!(removed, vec![own, handed], "the default drive first");
        assert_eq!(
            handover.removed_drives[1].name,
            format!("odtest-{}'s files", &earlier.to_string()[..8])
        );
        for drive in [own, handed] {
            assert!(!fx.exists("storage.drives", drive).await);
        }
        for root in [own_root, handed_root] {
            assert!(!fx.exists("storage.folders", root).await);
        }
        assert_eq!(
            fx.grants_on(&[own, handed, own_root, handed_root]).await,
            0,
            "no grant outlives the drive"
        );
        assert_eq!(fx.used(successor).await, 100, "nothing charged");
        fx.cleanup().await;
    }

    /// A drive whose only content is a file in the trash is handed over
    /// whole, the file still in the trash.
    #[tokio::test]
    async fn a_drive_holding_only_a_trashed_file_is_handed_over() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (drive, root) = fx.empty_personal_drive(departed).await;
        let (file, _) = fx.file(drive, root, 32, true).await;
        fx.charge(drive, departed, 32).await;

        let handover = fx.delete_user(departed, successor, caller).await.unwrap();

        assert!(handover.removed_drives.is_empty());
        let moved: Vec<(Uuid, i64)> = handover
            .drives
            .iter()
            .map(|d| (d.drive_id, d.bytes))
            .collect();
        assert_eq!(moved, vec![(drive, 32)]);
        let trashed: bool =
            sqlx::query_scalar("SELECT is_trashed FROM storage.files WHERE id = $1")
                .bind(file)
                .fetch_one(fx.pool.as_ref())
                .await
                .expect("the trashed file survived");
        assert!(trashed);
        assert_eq!(
            fx.role_of(successor, "drive", drive).await,
            Some(("owner".into(), false))
        );
        assert_eq!(fx.used(successor).await, 32);
        fx.cleanup().await;
    }

    /// A drive whose only bytes are history is handed over with it. A
    /// version cannot exist without its file row (composite foreign key,
    /// cascading), so this is the version case: the file is empty now
    /// and its earlier content is a version. A rule that looked at
    /// current content (bytes of live files) would remove it.
    #[tokio::test]
    async fn a_drive_holding_only_version_history_is_handed_over() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (drive, root) = fx.empty_personal_drive(departed).await;
        let (file, _) = fx.file(drive, root, 0, false).await;
        let version = fx.version(file, 100).await;
        fx.charge(drive, departed, 100).await;

        let handover = fx.delete_user(departed, successor, caller).await.unwrap();

        assert!(handover.removed_drives.is_empty());
        let moved: Vec<(Uuid, i64)> = handover
            .drives
            .iter()
            .map(|d| (d.drive_id, d.bytes))
            .collect();
        assert_eq!(moved, vec![(drive, 100)]);
        assert!(
            fx.exists("storage.file_versions", version).await,
            "the history moved with the drive"
        );
        assert_eq!(fx.used(successor).await, 100);
        fx.cleanup().await;
    }

    /// An empty drive that someone else can still reach is handed over:
    /// a colleague's grant on its root, or a public link to it (an
    /// upload link collects files into an empty folder).
    #[tokio::test]
    async fn an_empty_drive_someone_else_can_reach_is_handed_over() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let colleague = fx.user(0, 0).await;
        let granted = fx.user(0, 0).await;
        let linked = fx.user(0, 0).await;
        let (granted_drive, granted_root) = fx.empty_personal_drive(granted).await;
        fx.grant("user", colleague, "folder", granted_root, "editor")
            .await;
        let (linked_drive, linked_root) = fx.empty_personal_drive(linked).await;
        let link = fx.link(linked_root, linked).await;

        for (departed, drive) in [(granted, granted_drive), (linked, linked_drive)] {
            let handover = fx.delete_user(departed, successor, caller).await.unwrap();
            assert!(handover.removed_drives.is_empty());
            let moved: Vec<Uuid> = handover.drives.iter().map(|d| d.drive_id).collect();
            assert_eq!(moved, vec![drive]);
        }
        assert_eq!(
            fx.role_of(colleague, "folder", granted_root).await,
            Some(("editor".into(), false)),
            "the colleague keeps their access"
        );
        assert!(fx.exists("storage.shares", link).await, "the link survived");
        fx.cleanup().await;
    }

    /// Content that got into an empty drive just before the delete is
    /// seen: here a folder, created but not yet committed when the
    /// delete starts. The departure waits on the drive row, and the
    /// emptiness test runs after that wait, in a statement of its own,
    /// so it sees the folder and hands the drive over. Testing in the
    /// statement that takes the lock (or not locking first) would test
    /// against a snapshot from before the folder, then the drive's
    /// `ON DELETE CASCADE` would delete the folder.
    #[tokio::test]
    async fn content_landing_just_before_the_delete_keeps_the_drive() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (drive, root) = fx.empty_personal_drive(departed).await;

        let mut other = fx.pool.begin().await.unwrap();
        let other_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *other)
            .await
            .unwrap();
        let late: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, parent_id, drive_id, created_by)
             VALUES ('Late', $1, $2, $3) RETURNING id",
        )
        .bind(root)
        .bind(drive)
        .bind(caller)
        .fetch_one(&mut *other)
        .await
        .expect("folder");

        let commit_once_the_delete_waits = async {
            fx.wait_until_blocked_by(other_pid).await;
            other.commit().await.unwrap();
        };
        let (deleted, ()) = tokio::join!(
            fx.delete_user(departed, successor, caller),
            commit_once_the_delete_waits
        );
        let handover = deleted.expect("delete");

        assert!(handover.removed_drives.is_empty());
        let moved: Vec<Uuid> = handover.drives.iter().map(|d| d.drive_id).collect();
        assert_eq!(moved, vec![drive]);
        assert!(
            fx.exists("storage.folders", late).await,
            "the folder is kept"
        );
        fx.cleanup().await;
    }

    /// Nothing lands in a drive being removed: a folder created in it
    /// while the delete is still open waits for the delete, then fails
    /// on the missing drive; it is not created in a drive that is gone.
    #[tokio::test]
    async fn nothing_lands_in_an_empty_drive_while_its_removal_is_open() {
        let mut fx = Fx::new().await;
        let caller = fx.user(0, 0).await;
        let departed = fx.user(0, 0).await;
        let successor = fx.user(0, 0).await;
        let (drive, root) = fx.empty_personal_drive(departed).await;

        let user = fx.load(departed).await;
        let mut tx = fx.pool.begin().await.unwrap();
        let delete_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let handover = fx
            .service
            .hand_over_on_delete(&mut tx, &user, successor, caller)
            .await
            .unwrap();
        let removed: Vec<Uuid> = handover.removed_drives.iter().map(|d| d.drive_id).collect();
        assert_eq!(removed, vec![drive]);

        let late = sqlx::query(
            "INSERT INTO storage.folders (name, parent_id, drive_id, created_by)
             VALUES ('Late', $1, $2, $3)",
        )
        .bind(root)
        .bind(drive)
        .bind(caller)
        .execute(fx.pool.as_ref());
        let finish_once_the_insert_waits = async {
            fx.wait_until_blocked_by(delete_pid).await;
            sqlx::query("DELETE FROM auth.users WHERE id = $1")
                .bind(departed)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        };
        let (late, ()) = tokio::join!(late, finish_once_the_insert_waits);
        fx.service.finish(&handover).await;

        assert!(
            late.is_err(),
            "the folder must not land in the removed drive"
        );
        assert!(!fx.exists("storage.drives", drive).await);
        fx.cleanup().await;
    }
}
