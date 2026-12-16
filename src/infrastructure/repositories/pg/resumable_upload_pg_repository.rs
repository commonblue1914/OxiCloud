//! PostgreSQL side of resumable uploads (`storage.resumable_uploads`;
//! migration `20261210000000_resumable_uploads.sql`).
//!
//! The table is tenant-scoped by row-level security: every statement here
//! sees and changes only the calling task's tenant's rows. An upload id of
//! another tenant is therefore *not found*, by the same query and with the
//! same answer as an id that never existed. The one deliberate exception
//! is [`ResumableUploadPgRepository::tenant_of`], which the service calls
//! in a platform scope, detached from the request, to name the owning
//! tenant in the audit log.
//!
//! **Every state change is one conditional `UPDATE`.** There is no lock
//! and no read-then-write: the row's own values are the precondition
//! (`upload_offset = $expected`, `state = 'active'`, `expires_at > now()`),
//! so two requests racing on one upload cannot both win, in one process
//! or across several. The loser changes nothing.
//!
//! Design: `docs/architecture/resumable-uploads.md`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row, postgres::PgRow};
use uuid::Uuid;

use crate::application::ports::resumable_upload_ports::{
    StalePolicy, UploadRecord, UploadState, UploadTarget,
};
use crate::common::errors::DomainError;
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::infrastructure::repositories::pg::pg_error;

/// Every column the service reads, plus the database's own verdict on
/// expiry (so the app clock never disagrees with the guards below).
const COLUMNS: &str = "id, user_id, folder_id, file_id, filename, mime_type, \
     source_modified_at, on_conflict, base_hash, on_stale, metadata, \
     upload_length, upload_offset, parts, part_sizes, state, result_file_id, \
     created_at, expires_at, (expires_at <= now()) AS expired";

/// A row to insert. The caller has authorized the target already.
pub struct InsertUpload<'a> {
    pub user_id: Uuid,
    pub target: UploadTarget,
    pub filename: &'a str,
    pub mime_type: &'a str,
    pub source_modified_at: Option<i64>,
    pub on_conflict: ConflictPolicy,
    pub base_hash: Option<&'a str>,
    pub on_stale: StalePolicy,
    pub metadata: &'a str,
    pub length: u64,
    pub ttl_secs: u64,
    pub max_inflight_bytes_per_user: u64,
    /// 0 = no tenant-wide cap.
    pub max_inflight_bytes_per_tenant: u64,
}

/// Result of [`ResumableUploadPgRepository::create`].
pub enum CreateOutcome {
    Created(Box<UploadRecord>),
    /// The user's unfinished uploads already reserve this many bytes and
    /// the new one does not fit beside them.
    UserBudgetExceeded {
        reserved: u64,
    },
    /// Same, for the tenant as a whole.
    TenantBudgetExceeded {
        reserved: u64,
    },
}

/// Result of [`ResumableUploadPgRepository::claim_completion`].
pub struct CompletionClaim {
    pub record: UploadRecord,
    /// The claim replaced a stale one: an earlier attempt was cut off.
    pub retaken: bool,
    /// When the claim that was replaced had been taken (only if `retaken`).
    pub previous_claim_at: Option<DateTime<Utc>>,
    pub claimed_at: DateTime<Utc>,
}

pub struct ResumableUploadPgRepository {
    pool: Arc<PgPool>,
}

impl ResumableUploadPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn map_err(what: &str, e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend(
                "ResumableUpload",
                format!("Database unavailable: {e}"),
            );
        }
        DomainError::database_error(format!("resumable upload {what}: {e}"))
    }

    fn int(v: u64) -> Result<i64, DomainError> {
        i64::try_from(v).map_err(|_| DomainError::validation_error("size out of range".to_string()))
    }

    fn record(row: &PgRow) -> Result<UploadRecord, DomainError> {
        let get = |e: sqlx::Error| Self::map_err("decode", e);
        let folder_id: Option<Uuid> = row.try_get("folder_id").map_err(get)?;
        let file_id: Option<Uuid> = row.try_get("file_id").map_err(get)?;
        let target = match (folder_id, file_id) {
            (Some(f), None) => UploadTarget::Folder(f),
            (None, Some(f)) => UploadTarget::File(f),
            _ => {
                return Err(DomainError::internal_error(
                    "ResumableUpload",
                    "row has no single target",
                ));
            }
        };
        let on_conflict: String = row.try_get("on_conflict").map_err(get)?;
        let on_stale: String = row.try_get("on_stale").map_err(get)?;
        let state: String = row.try_get("state").map_err(get)?;
        let part_sizes: Vec<i64> = row.try_get("part_sizes").map_err(get)?;
        Ok(UploadRecord {
            id: row.try_get("id").map_err(get)?,
            user_id: row.try_get("user_id").map_err(get)?,
            target,
            filename: row.try_get("filename").map_err(get)?,
            mime_type: row.try_get("mime_type").map_err(get)?,
            source_modified_at: row.try_get("source_modified_at").map_err(get)?,
            on_conflict: on_conflict.parse().map_err(|e: String| {
                DomainError::internal_error("ResumableUpload", format!("stored policy: {e}"))
            })?,
            base_hash: row.try_get("base_hash").map_err(get)?,
            on_stale: on_stale.parse().map_err(|e: String| {
                DomainError::internal_error("ResumableUpload", format!("stored policy: {e}"))
            })?,
            metadata: row.try_get("metadata").map_err(get)?,
            length: row.try_get::<i64, _>("upload_length").map_err(get)? as u64,
            offset: row.try_get::<i64, _>("upload_offset").map_err(get)? as u64,
            parts: row.try_get("parts").map_err(get)?,
            part_sizes: part_sizes.into_iter().map(|s| s as u64).collect(),
            state: UploadState::parse(&state).ok_or_else(|| {
                DomainError::internal_error("ResumableUpload", format!("stored state: {state}"))
            })?,
            result_file_id: row.try_get("result_file_id").map_err(get)?,
            created_at: row.try_get("created_at").map_err(get)?,
            expires_at: row.try_get("expires_at").map_err(get)?,
            expired: row.try_get("expired").map_err(get)?,
        })
    }

    /// Insert a new upload if it fits the in-flight budgets. A budget of
    /// 0 is no budget (the default, as in OpenCloud): no lock, no sum.
    ///
    /// The budgets are sums of DECLARED lengths of unfinished, unexpired
    /// uploads: a reservation, taken before the first byte arrives, so
    /// abandoned uploads can never hold more disk than the budget allows.
    /// The check and the insert share one transaction behind an advisory
    /// lock on the user (and on the tenant when it has a cap), so
    /// concurrent creates cannot all read the same sum and all fit.
    pub async fn create(&self, new: InsertUpload<'_>) -> Result<CreateOutcome, DomainError> {
        let length = Self::int(new.length)?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| Self::map_err("begin", e))?;

        // Tenant lock first, then user: one order everywhere.
        if new.max_inflight_bytes_per_tenant > 0 {
            sqlx::query(
                "SELECT pg_advisory_xact_lock(hashtextextended(
                     'oxicloud.tus.tenant:' || COALESCE(auth.current_tenant_id()::text, ''), 0))",
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| Self::map_err("budget lock", e))?;
        }
        if new.max_inflight_bytes_per_user > 0 {
            sqlx::query(
                "SELECT pg_advisory_xact_lock(hashtextextended('oxicloud.tus.user:' || $1::text, 0))",
            )
            .bind(new.user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| Self::map_err("budget lock", e))?;

            let user_reserved: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(upload_length), 0)::bigint
                   FROM storage.resumable_uploads
                  WHERE user_id = $1 AND state <> 'completed' AND expires_at > now()",
            )
            .bind(new.user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| Self::map_err("user budget", e))?;
            if (user_reserved as u64).saturating_add(new.length) > new.max_inflight_bytes_per_user {
                return Ok(CreateOutcome::UserBudgetExceeded {
                    reserved: user_reserved as u64,
                });
            }
        }

        if new.max_inflight_bytes_per_tenant > 0 {
            // Row-level security scopes this sum to the caller's tenant.
            let tenant_reserved: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(upload_length), 0)::bigint
                   FROM storage.resumable_uploads
                  WHERE state <> 'completed' AND expires_at > now()",
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| Self::map_err("tenant budget", e))?;
            if (tenant_reserved as u64).saturating_add(new.length)
                > new.max_inflight_bytes_per_tenant
            {
                return Ok(CreateOutcome::TenantBudgetExceeded {
                    reserved: tenant_reserved as u64,
                });
            }
        }

        let (folder_id, file_id) = match new.target {
            UploadTarget::Folder(f) => (Some(f), None),
            UploadTarget::File(f) => (None, Some(f)),
        };
        let row = sqlx::query(&format!(
            "INSERT INTO storage.resumable_uploads
                 (user_id, folder_id, file_id, filename, mime_type, source_modified_at,
                  on_conflict, base_hash, on_stale, metadata, upload_length, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
                     now() + make_interval(secs => $12))
             RETURNING {COLUMNS}"
        ))
        .bind(new.user_id)
        .bind(folder_id)
        .bind(file_id)
        .bind(new.filename)
        .bind(new.mime_type)
        .bind(new.source_modified_at)
        .bind(new.on_conflict.as_str())
        .bind(new.base_hash)
        .bind(new.on_stale.as_str())
        .bind(new.metadata)
        .bind(length)
        .bind(new.ttl_secs as f64)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| Self::map_err("insert", e))?;
        let record = Self::record(&row)?;
        tx.commit().await.map_err(|e| Self::map_err("commit", e))?;
        Ok(CreateOutcome::Created(Box::new(record)))
    }

    /// The upload with this id in the calling task's tenant, if any.
    pub async fn find(&self, id: Uuid) -> Result<Option<UploadRecord>, DomainError> {
        let row = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM storage.resumable_uploads WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("find", e))?;
        row.as_ref().map(Self::record).transpose()
    }

    /// Which tenant an upload id belongs to. **Audit only**, and only
    /// meaningful in a platform scope (see the module docs).
    pub async fn tenant_of(&self, id: Uuid) -> Result<Option<Uuid>, DomainError> {
        sqlx::query_scalar("SELECT tenant_id FROM storage.resumable_uploads WHERE id = $1")
            .bind(id)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| Self::map_err("tenant_of", e))
    }

    /// Record one more part: the compare-and-swap that moves the offset.
    ///
    /// The expiry is NOT moved: an upload's deadline is fixed when it is
    /// created (the OpenCloud rule), so activity never extends it.
    ///
    /// Call it only after the part file is fsynced. `None` = the row was
    /// not in the expected state (another request moved the offset, the
    /// upload expired, completed or is gone) and NOTHING changed; the
    /// caller then discards its part file.
    pub async fn append_part(
        &self,
        id: Uuid,
        expected_offset: u64,
        part_name: &str,
        size: u64,
    ) -> Result<Option<UploadRecord>, DomainError> {
        let row = sqlx::query(&format!(
            "UPDATE storage.resumable_uploads
                SET upload_offset = upload_offset + $4,
                    parts = array_append(parts, $3),
                    part_sizes = array_append(part_sizes, $4),
                    updated_at = now()
              WHERE id = $1
                AND upload_offset = $2
                AND state = 'active'
                AND expires_at > now()
                AND upload_offset + $4 <= upload_length
            RETURNING {COLUMNS}"
        ))
        .bind(id)
        .bind(Self::int(expected_offset)?)
        .bind(part_name)
        .bind(Self::int(size)?)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("append", e))?;
        row.as_ref().map(Self::record).transpose()
    }

    /// Claim a fully received upload for completion.
    ///
    /// One request holds the claim at a time. A claim older than
    /// `stale_after_secs` belongs to a request that died (a crash, a
    /// killed connection) and is taken over; the caller is told so,
    /// because the file may already have been written.
    pub async fn claim_completion(
        &self,
        id: Uuid,
        stale_after_secs: u64,
    ) -> Result<Option<CompletionClaim>, DomainError> {
        let row = sqlx::query(&format!(
            "WITH old AS (
                 SELECT id AS old_id, state AS old_state, completing_since AS old_since
                   FROM storage.resumable_uploads
                  WHERE id = $1 FOR UPDATE
             ), upd AS (
                 UPDATE storage.resumable_uploads u
                    SET state = 'completing', completing_since = now(), updated_at = now()
                   FROM old
                  WHERE u.id = old.old_id
                    AND u.upload_offset = u.upload_length
                    AND (u.state = 'active'
                         OR (u.state = 'completing'
                             AND u.completing_since < now() - make_interval(secs => $2)))
                    AND (u.expires_at > now() OR u.state = 'completing')
                 RETURNING u.*
             )
             SELECT {COLUMNS}, old.old_state, old.old_since, now() AS claimed_at
               FROM upd JOIN old ON old.old_id = upd.id"
        ))
        .bind(id)
        .bind(stale_after_secs as f64)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("claim", e))?;
        let Some(row) = row else { return Ok(None) };
        let old_state: String = row
            .try_get("old_state")
            .map_err(|e| Self::map_err("decode", e))?;
        let retaken = old_state == "completing";
        Ok(Some(CompletionClaim {
            record: Self::record(&row)?,
            retaken,
            previous_claim_at: if retaken {
                row.try_get("old_since")
                    .map_err(|e| Self::map_err("decode", e))?
            } else {
                None
            },
            claimed_at: row
                .try_get("claimed_at")
                .map_err(|e| Self::map_err("decode", e))?,
        }))
    }

    /// Hand back a completion claim that did not end in a file (a refusal
    /// such as 409, 412 or 507). The bytes stay; the client may retry.
    pub async fn release_completion(&self, id: Uuid) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE storage.resumable_uploads
                SET state = 'active', completing_since = NULL, updated_at = now()
              WHERE id = $1 AND state = 'completing'",
        )
        .bind(id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("release", e))?;
        Ok(())
    }

    /// Change the conflict rules of an unfinished upload (a retry of a
    /// refused completion with another policy).
    pub async fn set_policies(
        &self,
        id: Uuid,
        on_conflict: Option<ConflictPolicy>,
        on_stale: Option<StalePolicy>,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE storage.resumable_uploads
                SET on_conflict = COALESCE($2, on_conflict),
                    on_stale = COALESCE($3, on_stale),
                    updated_at = now()
              WHERE id = $1 AND state = 'active'",
        )
        .bind(id)
        .bind(on_conflict.map(ConflictPolicy::as_str))
        .bind(on_stale.map(StalePolicy::as_str))
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("set policies", e))?;
        Ok(())
    }

    /// The upload became this file. The part list is cleared with it: the
    /// bytes are in the blob store now and the part files may go.
    pub async fn mark_completed(&self, id: Uuid, file_id: Uuid) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE storage.resumable_uploads
                SET state = 'completed', result_file_id = $2, completing_since = NULL,
                    parts = '{}', part_sizes = '{}', updated_at = now()
              WHERE id = $1 AND state = 'completing'",
        )
        .bind(id)
        .bind(file_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("complete", e))?;
        Ok(())
    }

    /// A file the caller created in `folder_id` with exactly this content
    /// since `since`: what a completion that was cut off after its write
    /// left behind. Lets a retaken completion adopt that file instead of
    /// storing the upload twice.
    pub async fn find_file_left_by_cut_off_completion(
        &self,
        folder_id: Uuid,
        blob_hash: &str,
        created_by: Uuid,
        since: DateTime<Utc>,
    ) -> Result<Option<Uuid>, DomainError> {
        sqlx::query_scalar(
            "SELECT id FROM storage.files
              WHERE folder_id = $1 AND blob_hash = $2 AND created_by = $3
                AND created_at >= $4 AND NOT is_trashed
              ORDER BY created_at DESC LIMIT 1",
        )
        .bind(folder_id)
        .bind(blob_hash)
        .bind(created_by)
        .bind(since)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("adopt lookup", e))
    }

    /// Termination by the creator. `false` = nothing deleted (gone, or a
    /// completion holds it).
    pub async fn delete(&self, id: Uuid, user_id: Uuid) -> Result<bool, DomainError> {
        let done = sqlx::query(
            "DELETE FROM storage.resumable_uploads
              WHERE id = $1 AND user_id = $2 AND state <> 'completing'",
        )
        .bind(id)
        .bind(user_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("delete", e))?;
        Ok(done.rows_affected() == 1)
    }

    /// Expired uploads of the calling tenant, in id order from `after`
    /// (exclusive). An upload being completed is left to its request
    /// unless that claim is stale too.
    pub async fn expired_page(
        &self,
        after: Option<Uuid>,
        limit: i64,
        stale_after_secs: u64,
    ) -> Result<Vec<Uuid>, DomainError> {
        sqlx::query_scalar(
            "SELECT id FROM storage.resumable_uploads
              WHERE expires_at <= now()
                AND ($1::uuid IS NULL OR id > $1)
                AND (state <> 'completing'
                     OR completing_since < now() - make_interval(secs => $3))
              ORDER BY id
              LIMIT $2",
        )
        .bind(after)
        .bind(limit)
        .bind(stale_after_secs as f64)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("expired page", e))
    }

    /// Remove the row of an upload that is (still) expired. An expired
    /// upload can never be revived (`append_part` refuses it), so this
    /// cannot race a write.
    pub async fn delete_expired(&self, id: Uuid) -> Result<bool, DomainError> {
        let done = sqlx::query(
            "DELETE FROM storage.resumable_uploads WHERE id = $1 AND expires_at <= now()",
        )
        .bind(id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("delete expired", e))?;
        Ok(done.rows_affected() == 1)
    }

    /// Unfinished uploads of the calling tenant, every user's, in id
    /// order from `after` (exclusive). For the tenant's administrators.
    /// `expired`: `Some(true)` only expired ones, `Some(false)` only
    /// live ones, `None` both.
    pub async fn list_unfinished(
        &self,
        expired: Option<bool>,
        after: Option<Uuid>,
        limit: i64,
    ) -> Result<Vec<UploadRecord>, DomainError> {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM storage.resumable_uploads
              WHERE state <> 'completed'
                AND ($1::bool IS NULL OR (expires_at <= now()) = $1)
                AND ($2::uuid IS NULL OR id > $2)
              ORDER BY id
              LIMIT $3"
        ))
        .bind(expired)
        .bind(after)
        .bind(limit)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("list unfinished", e))?;
        rows.iter().map(Self::record).collect()
    }

    /// Removal by an administrator of the calling tenant: any unfinished
    /// upload, whoever created it. An upload a live request is completing
    /// is left to that request (`false`), as in [`Self::delete`]; a stale
    /// claim does not protect it.
    pub async fn delete_unfinished(
        &self,
        id: Uuid,
        stale_after_secs: u64,
    ) -> Result<bool, DomainError> {
        let done = sqlx::query(
            "DELETE FROM storage.resumable_uploads
              WHERE id = $1
                AND state <> 'completed'
                AND (state <> 'completing'
                     OR completing_since < now() - make_interval(secs => $2))",
        )
        .bind(id)
        .bind(stale_after_secs as f64)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("admin delete", e))?;
        Ok(done.rows_affected() == 1)
    }

    /// Remove an upload its own completion found unusable (its content
    /// does not match the checksum the client declared). Claim-checked
    /// like [`Self::renew_claim`].
    pub async fn delete_claimed(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
    ) -> Result<bool, DomainError> {
        let done = sqlx::query(
            "DELETE FROM storage.resumable_uploads
              WHERE id = $1 AND state = 'completing' AND completing_since = $2",
        )
        .bind(id)
        .bind(claimed_at)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("delete claimed", e))?;
        Ok(done.rows_affected() == 1)
    }

    /// Which of these ids have a row in the calling tenant.
    pub async fn existing(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, DomainError> {
        sqlx::query_scalar("SELECT id FROM storage.resumable_uploads WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| Self::map_err("existing", e))
    }
}

impl ResumableUploadPgRepository {
    /// Confirm a completion claim is still the caller's and push its
    /// clock forward. `None` = the claim was taken over (this request was
    /// slower than the stale threshold) and the caller must NOT write.
    pub async fn renew_claim(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, DomainError> {
        sqlx::query_scalar(
            "UPDATE storage.resumable_uploads
                SET completing_since = clock_timestamp(), updated_at = now()
              WHERE id = $1 AND state = 'completing' AND completing_since = $2
            RETURNING completing_since",
        )
        .bind(id)
        .bind(claimed_at)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("renew claim", e))
    }

    /// Hand back a claim, but only the caller's own (see `renew_claim`).
    pub async fn release_claim(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        sqlx::query(
            "UPDATE storage.resumable_uploads
                SET state = 'active', completing_since = NULL, updated_at = now()
              WHERE id = $1 AND state = 'completing' AND completing_since = $2",
        )
        .bind(id)
        .bind(claimed_at)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("release", e))?;
        Ok(())
    }

    /// The upload became this file (claim-checked like `renew_claim`).
    pub async fn complete_claim(
        &self,
        id: Uuid,
        claimed_at: DateTime<Utc>,
        file_id: Uuid,
    ) -> Result<bool, DomainError> {
        let done = sqlx::query(
            "UPDATE storage.resumable_uploads
                SET state = 'completed', result_file_id = $3, completing_since = NULL,
                    parts = '{}', part_sizes = '{}', updated_at = now()
              WHERE id = $1 AND state = 'completing' AND completing_since = $2",
        )
        .bind(id)
        .bind(claimed_at)
        .bind(file_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("complete", e))?;
        Ok(done.rows_affected() == 1)
    }
}
