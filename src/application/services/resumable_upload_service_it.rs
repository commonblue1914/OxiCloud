//! Resumable uploads against a real database and a real blob store.
//!
//! Every test seeds its OWN user and drive, so the per-user budget and
//! the drive quota it asserts on are not shared with any other test in
//! this binary (`AGENTS.md` § DB integration tests share one database).
//! Each fixture also has its own storage directory, so the part files
//! and the orphan sweep are its own as well.
//!
//! "Restart" is `Fx::restarted`: every service object is built again over
//! the same database and the same directory, as a new process would.

use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use tempfile::TempDir;
use uuid::Uuid;

use super::{Completed, ResumableUploadService};
use crate::application::ports::blob_storage_ports::BlobStorageBackend;
use crate::application::ports::resumable_upload_ports::{
    NewUpload, ResumableError, ResumableLimits, SaveKind, StalePolicy, UploadRecord, UploadState,
    UploadTarget,
};
use crate::application::services::file_upload_service::FileUploadService;
use crate::application::services::storage_usage_service::StorageUsageService;
use crate::common::tenant_context;
use crate::domain::entities::tenant::DEFAULT_TENANT_ID;
use crate::domain::errors::ErrorKind;
use crate::domain::services::name_conflict::ConflictPolicy;
use crate::infrastructure::repositories::pg::resumable_upload_pg_repository::ResumableUploadPgRepository;
use crate::infrastructure::repositories::pg::{
    FileBlobReadRepository, FileBlobWriteRepository, FolderDbRepository, SubjectGroupPgRepository,
    UserPgRepository,
};
use crate::infrastructure::scheduler::RunOutcome;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;
use crate::infrastructure::services::resumable_upload_parts::ResumablePartStore;
use crate::infrastructure::services::resumable_uploads_expiry_service::{
    ResumableUploadsExpiry, UNLINK_FAILED_REASON,
};
use crate::integration_test_support::{ensure_clean_test_db, test_db_url};
use crate::interfaces::upload_ingest;

const GIB: u64 = 1024 * 1024 * 1024;

fn limits() -> ResumableLimits {
    ResumableLimits {
        max_size: GIB,
        ttl_secs: 3600,
        max_inflight_bytes_per_user: GIB,
        max_inflight_bytes_per_tenant: 0,
    }
}

struct Fx {
    pool: Arc<sqlx::PgPool>,
    dir: Arc<TempDir>,
    limits: ResumableLimits,
    svc: Arc<ResumableUploadService>,
    dedup: Arc<BlobHandler>,
    repo: Arc<ResumableUploadPgRepository>,
    parts: Arc<ResumablePartStore>,
}

impl Fx {
    async fn new(limits: ResumableLimits) -> Self {
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        ensure_clean_test_db(&pool).await;
        Self::over(Arc::new(pool), Arc::new(TempDir::new().unwrap()), limits).await
    }

    /// The same database and directory, every object built anew.
    async fn restarted(&self) -> Self {
        Self::over(self.pool.clone(), self.dir.clone(), self.limits).await
    }

    async fn over(pool: Arc<sqlx::PgPool>, dir: Arc<TempDir>, limits: ResumableLimits) -> Self {
        let backend = Arc::new(LocalBlobBackend::new(&dir.path().join(".blobs")));
        backend.initialize().await.expect("init backend");
        let dedup = Arc::new(BlobHandler::new(backend, pool.clone(), pool.clone()));
        let folder_repo = Arc::new(FolderDbRepository::new(pool.clone()));
        let file_read = Arc::new(FileBlobReadRepository::new(
            pool.clone(),
            dedup.clone(),
            folder_repo.clone(),
        ));
        let file_write = Arc::new(FileBlobWriteRepository::new(
            pool.clone(),
            dedup.clone(),
            moka::sync::Cache::builder().max_capacity(100).build(),
        ));
        let authz = Arc::new(PgAclEngine::new(
            pool.clone(),
            folder_repo,
            file_read.clone(),
            Arc::new(SubjectGroupPgRepository::new(pool.clone())),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ));
        let usage = Arc::new(StorageUsageService::new(
            pool.clone(),
            Arc::new(UserPgRepository::new(pool.clone())),
        ));
        let uploads = Arc::new(
            FileUploadService::new_with_read(file_write, file_read.clone())
                .with_storage_usage_service(usage.clone())
                .with_authorization(authz.clone()),
        );
        let repo = Arc::new(ResumableUploadPgRepository::new(pool.clone()));
        let parts = Arc::new(ResumablePartStore::new(
            &dir.path().join(".uploads"),
            dir.path(),
        ));
        let svc = Arc::new(ResumableUploadService::new(
            repo.clone(),
            parts.clone(),
            uploads,
            file_read,
            authz,
            Some(usage),
            limits,
        ));
        Self {
            pool,
            dir,
            limits,
            svc,
            dedup,
            repo,
            parts,
        }
    }

    /// A user of their own with a shared drive they own. Returns
    /// `(user, drive, root folder)`.
    async fn seed(&self, drive_quota: Option<i64>) -> (Uuid, Uuid, Uuid) {
        let tag = Uuid::new_v4().simple().to_string();
        // One transaction: a root folder is only accepted together with
        // the drive that points at it (checked at commit).
        let mut tx = self.pool.begin().await.unwrap();
        let user: Uuid = sqlx::query_scalar(
            "INSERT INTO auth.users (username, email, password_hash, role,
                                     storage_quota_bytes, storage_used_bytes, active, is_external)
             VALUES ($1, $1 || '@example.test', NULL, 'user'::auth.userrole,
                     1099511627776, 0, TRUE, FALSE)
             RETURNING id",
        )
        .bind(format!("rust-test-tus-{}", &tag[..12]))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let drive: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.drives (kind, quota_bytes, used_bytes)
             VALUES ('shared', $1, 0) RETURNING id",
        )
        .bind(drive_quota)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let root: Uuid = sqlx::query_scalar(
            "INSERT INTO storage.folders (name, drive_id, created_by, updated_by)
             VALUES ($1, $2, $3, $3) RETURNING id",
        )
        .bind(format!("rust-test-tus-{}", &tag[..12]))
        .bind(drive)
        .bind(user)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        sqlx::query("UPDATE storage.drives SET root_folder_id = $2 WHERE id = $1")
            .bind(drive)
            .bind(root)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO storage.role_grants
                 (subject_type, subject_id, resource_type, resource_id, role, granted_by)
             VALUES ('user', $1, 'drive', $2, 'owner', $1)",
        )
        .bind(user)
        .bind(drive)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        (user, drive, root)
    }

    /// Best effort: an assertion that failed earlier leaves these behind,
    /// and nothing else reads them (every test seeds its own).
    async fn cleanup(&self, user: Uuid, drive: Uuid) {
        for sql in [
            "DELETE FROM storage.resumable_uploads WHERE user_id = $1",
            "DELETE FROM storage.files WHERE drive_id = $2",
            "DELETE FROM storage.role_grants WHERE resource_id = $2",
            "UPDATE storage.drives SET root_folder_id = NULL WHERE id = $2",
            "DELETE FROM storage.folders WHERE drive_id = $2",
            "DELETE FROM storage.drives WHERE id = $2",
            "DELETE FROM auth.users WHERE id = $1",
        ] {
            let mut q = sqlx::query(sql);
            if sql.contains("$1") {
                q = q.bind(user);
            }
            if sql.contains("$2") {
                if !sql.contains("$1") {
                    // Positional: a statement using only `$2` still needs `$1`.
                    q = sqlx::query(sql).bind(user);
                }
                q = q.bind(drive);
            }
            let _ = q.execute(self.pool.as_ref()).await;
        }
    }

    fn new_file(&self, folder: Uuid, name: &str, length: u64) -> NewUpload {
        NewUpload {
            target: UploadTarget::Folder(folder),
            filename: Some(name.to_string()),
            mime_type: Some("application/octet-stream".to_string()),
            source_modified_at: None,
            on_conflict: ConflictPolicy::Fail,
            base_hash: None,
            on_stale: StalePolicy::Fail,
            metadata: String::new(),
            length,
        }
    }

    fn new_version(&self, file: Uuid, length: u64, base: Option<&str>) -> NewUpload {
        NewUpload {
            target: UploadTarget::File(file),
            filename: None,
            mime_type: None,
            source_modified_at: None,
            on_conflict: ConflictPolicy::Fail,
            base_hash: base.map(str::to_string),
            on_stale: StalePolicy::Fail,
            metadata: String::new(),
            length,
        }
    }

    /// What a PATCH does: stream to the slot, then record it.
    async fn patch(
        &self,
        user: Uuid,
        id: Uuid,
        offset: u64,
        bytes: &[u8],
    ) -> Result<UploadRecord, ResumableError> {
        let slot = self.svc.prepare_append(user, id, offset).await?;
        tokio::fs::write(&slot.path, bytes).await.unwrap();
        self.svc.commit_append(&slot, bytes.len() as u64).await
    }

    /// What the door does once every byte is in: assemble and store.
    async fn complete(&self, user: Uuid, id: Uuid) -> Result<Option<Completed>, ResumableError> {
        let Some(ticket) = self.svc.begin_completion(user, id).await? else {
            return Ok(None);
        };
        let ingested = upload_ingest::ingest_stream_to_cas(
            upload_ingest::stream_from_files(ticket.part_paths.clone()),
            &self.dedup,
            &ticket.record.filename,
            &ticket.record.mime_type,
            usize::MAX,
            None,
        )
        .await
        .map_err(|e| panic!("ingest failed: {e:?}"))
        .unwrap();
        self.svc
            .finish_completion(ticket, ingested.stored(), "tester")
            .await
            .map(Some)
    }

    async fn upload_whole(
        &self,
        user: Uuid,
        new: NewUpload,
        content: &[u8],
    ) -> Result<Completed, ResumableError> {
        let rec = self.svc.create(user, new).await?;
        self.patch(user, rec.id, 0, content).await?;
        Ok(self.complete(user, rec.id).await?.expect("fully received"))
    }
}

fn kind_of(e: &ResumableError) -> Option<ErrorKind> {
    match e {
        ResumableError::Domain(d) => Some(d.kind),
        _ => None,
    }
}

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

async fn in_tenant<F: std::future::Future>(f: F) -> F::Output {
    tenant_context::scope(DEFAULT_TENANT_ID, f).await
}

#[tokio::test]
async fn the_offset_is_durable_and_an_upload_resumes_after_a_restart() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (user, drive, root) = fx.seed(None).await;
        let content = b"0123456789abcdef";

        let rec = fx
            .svc
            .create(user, fx.new_file(root, "resume.bin", content.len() as u64))
            .await
            .unwrap();
        let id = rec.id;
        assert_eq!((rec.offset, rec.state), (0, UploadState::Active));

        assert_eq!(
            fx.patch(user, id, 0, &content[..5]).await.unwrap().offset,
            5
        );

        // A request that was cut off before its bytes were recorded:
        // the file is on disk, the row does not mention it. Those bytes
        // are not part of the upload.
        let stray = fx.svc.prepare_append(user, id, 5).await.unwrap();
        tokio::fs::write(&stray.path, b"XXXX").await.unwrap();
        assert_eq!(fx.svc.status(user, id).await.unwrap().offset, 5);

        // "Restart": new objects, same database, same disk.
        let fx2 = fx.restarted().await;
        let seen = fx2.svc.status(user, id).await.unwrap();
        assert_eq!((seen.offset, seen.length), (5, 16));

        // Resuming anywhere but the exact byte is refused, and says where.
        match fx2.patch(user, id, 3, b"zz").await {
            Err(ResumableError::OffsetMismatch { current }) => assert_eq!(current, 5),
            other => panic!("expected an offset mismatch, got {other:?}"),
        }
        // More than the upload has room for is never recorded.
        let rec = fx2.patch(user, id, 5, &content[5..]).await.unwrap();
        assert!(rec.is_fully_received());

        let done = fx2.complete(user, id).await.unwrap().unwrap();
        assert_eq!(done.kind, SaveKind::Created);
        assert_eq!(done.file.name, "resume.bin");
        assert_eq!(done.file.size, 16);
        // Byte for byte what was sent; the stray part is not in it.
        assert_eq!(done.file.content_hash, hash(content));

        // The row stays until expiry so the client can still read the
        // final offset; the bytes are in the blob store and gone here.
        let after = fx2.svc.status(user, id).await.unwrap();
        assert_eq!(after.state, UploadState::Completed);
        assert_eq!(after.offset, 16);
        assert_eq!(
            after.result_file_id.map(|f| f.to_string()),
            Some(done.file.id.clone())
        );
        assert!(!fx2.parts.upload_dir(id).unwrap().exists());
        // Completing twice is a no-op, not a second file.
        assert!(fx2.complete(user, id).await.unwrap().is_none());

        fx.cleanup(user, drive).await;
    })
    .await;
}

#[tokio::test]
async fn requests_racing_on_one_offset_have_one_winner_and_lose_no_bytes() {
    in_tenant(async {
        let fx = Arc::new(Fx::new(limits()).await);
        let (user, drive, root) = fx.seed(None).await;
        let id = fx
            .svc
            .create(user, fx.new_file(root, "race.bin", 8))
            .await
            .unwrap()
            .id;

        // Eight requests, all told "the offset is 0", each with its own
        // eight bytes, released together.
        let gate = Arc::new(tokio::sync::Barrier::new(8));
        let mut tasks = Vec::new();
        for n in 0..8u8 {
            let fx = fx.clone();
            let gate = gate.clone();
            tasks.push(tenant_context::spawn(async move {
                let body = [b'a' + n; 8];
                let slot = fx.svc.prepare_append(user, id, 0).await.unwrap();
                tokio::fs::write(&slot.path, body).await.unwrap();
                gate.wait().await;
                (body, fx.svc.commit_append(&slot, 8).await)
            }));
        }
        let mut winner = None;
        for t in tasks {
            let (body, result) = t.await.unwrap();
            match result {
                Ok(rec) => {
                    assert_eq!(rec.offset, 8);
                    assert!(winner.replace(body).is_none(), "two requests both won");
                }
                // The loser learns the real offset (or that the winner is
                // already being completed); it never overwrites.
                Err(ResumableError::OffsetMismatch { current }) => assert_eq!(current, 8),
                Err(other) => panic!("unexpected loser outcome: {other:?}"),
            }
        }
        let winner = winner.expect("exactly one request must win");

        let rec = fx.svc.status(user, id).await.unwrap();
        assert_eq!((rec.offset, rec.parts.len()), (8, 1));
        // Only the winner's part is left on disk.
        let mut left = tokio::fs::read_dir(fx.parts.upload_dir(id).unwrap())
            .await
            .unwrap();
        let mut files = 0;
        while left.next_entry().await.unwrap().is_some() {
            files += 1;
        }
        assert_eq!(files, 1);

        let done = fx.complete(user, id).await.unwrap().unwrap();
        assert_eq!(done.file.content_hash, hash(&winner));

        fx.cleanup(user, drive).await;
    })
    .await;
}

#[tokio::test]
async fn two_uploads_racing_for_one_name_both_keep_their_bytes() {
    in_tenant(async {
        let fx = Arc::new(Fx::new(limits()).await);
        let (user, drive, root) = fx.seed(None).await;

        // Both are created while the name is free, so both pass the
        // early check; the collision is decided at completion.
        let mut ids = Vec::new();
        for body in [b"first!!!", b"second!!"] {
            let id = fx
                .svc
                .create(user, fx.new_file(root, "same.txt", 8))
                .await
                .unwrap()
                .id;
            fx.patch(user, id, 0, body).await.unwrap();
            ids.push(id);
        }
        let (a, b) = {
            let (fa, fb) = (fx.clone(), fx.clone());
            let (ia, ib) = (ids[0], ids[1]);
            let ta = tenant_context::spawn(async move { fa.complete(user, ia).await });
            let tb = tenant_context::spawn(async move { fb.complete(user, ib).await });
            (ta.await.unwrap(), tb.await.unwrap())
        };
        let (won, lost_id) = match (a, b) {
            (Ok(Some(done)), Err(e)) => {
                assert_eq!(kind_of(&e), Some(ErrorKind::AlreadyExists));
                (done, ids[1])
            }
            (Err(e), Ok(Some(done))) => {
                assert_eq!(kind_of(&e), Some(ErrorKind::AlreadyExists));
                (done, ids[0])
            }
            other => panic!("expected one file and one 409, got {other:?}"),
        };
        assert_eq!(
            (won.kind, won.file.name.as_str()),
            (SaveKind::Created, "same.txt")
        );

        // The refused upload is intact: every byte still there, claim
        // released, ready to be completed under another rule.
        let lost = fx.svc.status(user, lost_id).await.unwrap();
        assert_eq!((lost.state, lost.offset), (UploadState::Active, 8));
        let lost_body: &[u8] = if lost_id == ids[0] {
            b"first!!!"
        } else {
            b"second!!"
        };

        fx.svc
            .set_policies(user, lost_id, Some(ConflictPolicy::Rename), None)
            .await
            .unwrap();
        let renamed = fx.complete(user, lost_id).await.unwrap().unwrap();
        assert_eq!(renamed.kind, SaveKind::Renamed);
        assert_eq!(renamed.file.name, "same (2).txt");
        assert_eq!(renamed.file.content_hash, hash(lost_body));
        assert_ne!(renamed.file.id, won.file.id);

        // `replace`: new content of the file that holds the name.
        let mut third = fx.new_file(root, "same.txt", 5);
        third.on_conflict = ConflictPolicy::Replace;
        let replaced = fx.upload_whole(user, third, b"third").await.unwrap();
        assert_eq!(replaced.kind, SaveKind::Updated);
        assert_eq!(replaced.file.id, won.file.id);
        assert_eq!(replaced.file.content_hash, hash(b"third"));

        // The default refuses a taken name before any byte is sent.
        let early = fx
            .svc
            .create(user, fx.new_file(root, "same.txt", 3))
            .await
            .unwrap_err();
        assert_eq!(kind_of(&early), Some(ErrorKind::AlreadyExists));

        fx.cleanup(user, drive).await;
    })
    .await;
}

#[tokio::test]
async fn a_stale_update_is_refused_by_default_and_kept_as_a_copy_on_request() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (user, drive, root) = fx.seed(None).await;
        let v1 = fx
            .upload_whole(user, fx.new_file(root, "doc.txt", 2), b"v1")
            .await
            .unwrap();
        let file = Uuid::parse_str(&v1.file.id).unwrap();

        // A writer starts from v1 …
        let mine = fx
            .svc
            .create(user, fx.new_version(file, 4, Some(&v1.file.content_hash)))
            .await
            .unwrap()
            .id;
        fx.patch(user, mine, 0, b"mine").await.unwrap();
        // … and someone else saves v2 first (no base: unconditional).
        let v2 = fx
            .upload_whole(user, fx.new_version(file, 2, None), b"v2")
            .await
            .unwrap();
        assert_eq!(
            (v2.kind, v2.file.id.as_str()),
            (SaveKind::Updated, v1.file.id.as_str())
        );

        // Default: 412, and the file still holds v2.
        let stale = fx.complete(user, mine).await.unwrap_err();
        assert_eq!(kind_of(&stale), Some(ErrorKind::PreconditionFailed));
        let current: String =
            sqlx::query_scalar("SELECT blob_hash FROM storage.files WHERE id = $1")
                .bind(file)
                .fetch_one(fx.pool.as_ref())
                .await
                .unwrap();
        assert_eq!(current, hash(b"v2"));
        // A new upload from the stale base is refused before any byte.
        let early = fx
            .svc
            .create(user, fx.new_version(file, 4, Some(&v1.file.content_hash)))
            .await
            .unwrap_err();
        assert_eq!(kind_of(&early), Some(ErrorKind::PreconditionFailed));

        // On request the stale bytes are kept next to the file.
        fx.svc
            .set_policies(user, mine, None, Some(StalePolicy::ConflictedCopy))
            .await
            .unwrap();
        let copy = fx.complete(user, mine).await.unwrap().unwrap();
        assert_eq!(copy.kind, SaveKind::ConflictedCopy);
        assert_ne!(copy.file.id, v1.file.id);
        assert!(
            copy.file.name.starts_with("doc (conflicted copy ")
                && copy.file.name.ends_with(" tester).txt"),
            "unexpected name {}",
            copy.file.name
        );
        assert_eq!(copy.file.content_hash, hash(b"mine"));
        let current: String =
            sqlx::query_scalar("SELECT blob_hash FROM storage.files WHERE id = $1")
                .bind(file)
                .fetch_one(fx.pool.as_ref())
                .await
                .unwrap();
        assert_eq!(current, hash(b"v2"), "the file itself must be untouched");

        fx.cleanup(user, drive).await;
    })
    .await;
}

#[tokio::test]
async fn quota_is_checked_at_creation_and_again_at_completion() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (user, drive, root) = fx.seed(Some(100)).await;

        // Does not fit beside what the drive holds: refused up front.
        let too_big = fx
            .svc
            .create(user, fx.new_file(root, "big.bin", 101))
            .await
            .unwrap_err();
        assert_eq!(kind_of(&too_big), Some(ErrorKind::QuotaExceeded));

        // Fits now …
        let id = fx
            .svc
            .create(user, fx.new_file(root, "fits.bin", 60))
            .await
            .unwrap()
            .id;
        fx.patch(user, id, 0, &[7u8; 60]).await.unwrap();
        // … but the drive fills up while the bytes travel.
        sqlx::query("UPDATE storage.drives SET used_bytes = 90 WHERE id = $1")
            .bind(drive)
            .execute(fx.pool.as_ref())
            .await
            .unwrap();
        let full = fx.complete(user, id).await.unwrap_err();
        assert_eq!(kind_of(&full), Some(ErrorKind::QuotaExceeded));
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.files WHERE folder_id = $1 AND name = 'fits.bin'",
        )
        .bind(root)
        .fetch_one(fx.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(n, 0, "a refused completion must not leave a file");

        // The bytes are kept: once there is room the same upload completes.
        let kept = fx.svc.status(user, id).await.unwrap();
        assert_eq!((kept.state, kept.offset), (UploadState::Active, 60));
        sqlx::query("UPDATE storage.drives SET used_bytes = 0 WHERE id = $1")
            .bind(drive)
            .execute(fx.pool.as_ref())
            .await
            .unwrap();
        let done = fx.complete(user, id).await.unwrap().unwrap();
        assert_eq!(done.file.size, 60);

        fx.cleanup(user, drive).await;
    })
    .await;
}

#[tokio::test]
async fn unfinished_uploads_are_bounded_per_user_and_per_tenant() {
    in_tenant(async {
        let fx = Fx::new(ResumableLimits {
            max_size: 100,
            ttl_secs: 3600,
            max_inflight_bytes_per_user: 150,
            max_inflight_bytes_per_tenant: 0,
        })
        .await;
        let (user, drive, root) = fx.seed(None).await;

        // Above `Tus-Max-Size`.
        assert!(matches!(
            fx.svc.create(user, fx.new_file(root, "a.bin", 101)).await,
            Err(ResumableError::TooLarge { max: 100 })
        ));
        // 100 reserved; 60 more would be 160 > 150.
        let first = fx
            .svc
            .create(user, fx.new_file(root, "a.bin", 100))
            .await
            .unwrap()
            .id;
        let over = fx
            .svc
            .create(user, fx.new_file(root, "b.bin", 60))
            .await
            .unwrap_err();
        assert_eq!(kind_of(&over), Some(ErrorKind::QuotaExceeded));
        // 50 still fits, and cancelling gives the reservation back.
        fx.svc
            .create(user, fx.new_file(root, "c.bin", 50))
            .await
            .unwrap();
        fx.svc.terminate(user, first).await.unwrap();
        fx.svc
            .create(user, fx.new_file(root, "b.bin", 60))
            .await
            .unwrap();

        // The tenant-wide cap. Its sum covers every upload of the tenant,
        // so the only claim made here is one no other test can change:
        // more than the whole cap never fits.
        let tight = Fx::over(
            fx.pool.clone(),
            fx.dir.clone(),
            ResumableLimits {
                max_size: 100,
                ttl_secs: 3600,
                max_inflight_bytes_per_user: GIB,
                max_inflight_bytes_per_tenant: 5,
            },
        )
        .await;
        let (user2, drive2, root2) = tight.seed(None).await;
        let over = tight
            .svc
            .create(user2, tight.new_file(root2, "t.bin", 10))
            .await
            .unwrap_err();
        assert_eq!(kind_of(&over), Some(ErrorKind::QuotaExceeded));

        fx.cleanup(user, drive).await;
        fx.cleanup(user2, drive2).await;
    })
    .await;
}

#[tokio::test]
async fn only_the_creator_reaches_an_upload_and_everyone_else_gets_not_found() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (owner, drive, root) = fx.seed(None).await;
        let (other, drive2, _) = fx.seed(None).await;

        // No write permission on the target: nothing is created.
        let denied = fx
            .svc
            .create(other, fx.new_file(root, "x.bin", 4))
            .await
            .unwrap_err();
        assert!(
            matches!(
                kind_of(&denied),
                Some(ErrorKind::NotFound | ErrorKind::AccessDenied)
            ),
            "got {denied:?}"
        );

        let id = fx
            .svc
            .create(owner, fx.new_file(root, "x.bin", 4))
            .await
            .unwrap()
            .id;
        fx.patch(owner, id, 0, b"ab").await.unwrap();

        // Another user, and an id that never existed, get the same answer
        // from every operation.
        for (who, which) in [(other, id), (owner, Uuid::new_v4())] {
            let outcomes = [
                fx.svc.status(who, which).await.err(),
                fx.svc.prepare_append(who, which, 2).await.err(),
                fx.svc.begin_completion(who, which).await.err(),
                fx.svc.terminate(who, which).await.err(),
                fx.svc
                    .set_policies(who, which, Some(ConflictPolicy::Rename), None)
                    .await
                    .err(),
            ];
            for o in outcomes {
                let e = o.expect("must be refused");
                assert_eq!(kind_of(&e), Some(ErrorKind::NotFound), "got {e:?}");
            }
        }
        // Untouched by all of that.
        assert_eq!(fx.svc.status(owner, id).await.unwrap().offset, 2);

        // The creator cancels: row and bytes are gone.
        let dir = fx.parts.upload_dir(id).unwrap();
        assert!(dir.exists());
        fx.svc.terminate(owner, id).await.unwrap();
        assert!(!dir.exists());
        let gone = fx.svc.status(owner, id).await.unwrap_err();
        assert_eq!(kind_of(&gone), Some(ErrorKind::NotFound));

        fx.cleanup(owner, drive).await;
        fx.cleanup(other, drive2).await;
    })
    .await;
}

#[tokio::test]
async fn the_expiry_job_frees_expired_uploads_and_pauses_on_what_it_cannot_remove() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (user, drive, root) = fx.seed(None).await;
        let job = ResumableUploadsExpiry::new(fx.repo.clone(), fx.parts.clone())
            .with_orphan_grace(Duration::ZERO);

        let mut ids = Vec::new();
        for name in ["gone.bin", "stuck.bin", "live.bin"] {
            let id = fx
                .svc
                .create(user, fx.new_file(root, name, 10))
                .await
                .unwrap()
                .id;
            fx.patch(user, id, 0, b"12345").await.unwrap();
            ids.push(id);
        }
        // `gone` < `stuck` in the job's order, whatever ids were drawn.
        let (mut gone, mut stuck, live) = (ids[0], ids[1], ids[2]);
        if gone > stuck {
            std::mem::swap(&mut gone, &mut stuck);
        }
        sqlx::query(
            "UPDATE storage.resumable_uploads SET expires_at = now() - interval '1 minute'
              WHERE id = ANY($1)",
        )
        .bind(vec![gone, stuck])
        .execute(fx.pool.as_ref())
        .await
        .unwrap();

        // Expired = refused at once, before any job has run.
        assert!(matches!(
            fx.svc.status(user, gone).await,
            Err(ResumableError::Expired)
        ));
        assert!(matches!(
            fx.patch(user, gone, 5, b"67890").await,
            Err(ResumableError::Expired)
        ));

        // `stuck`'s bytes cannot be removed: its directory is replaced by
        // a plain file, which a recursive directory removal refuses.
        let stuck_dir = fx.parts.upload_dir(stuck).unwrap();
        tokio::fs::remove_dir_all(&stuck_dir).await.unwrap();
        tokio::fs::write(&stuck_dir, b"not a directory")
            .await
            .unwrap();
        // And bytes no row accounts for.
        let orphan = Uuid::new_v4();
        let (_, orphan_part) = fx.parts.new_part(orphan).await.unwrap();
        tokio::fs::write(&orphan_part, b"orphan").await.unwrap();

        let report = job.sweep(None, None).await.unwrap();
        // Own keys only: other tests' rows are in the same table.
        assert!(fx.repo.find(gone).await.unwrap().is_none());
        assert!(!fx.parts.upload_dir(gone).unwrap().exists());
        assert!(
            fx.repo.find(stuck).await.unwrap().is_some(),
            "a row whose bytes could not be removed must be kept"
        );
        assert!(fx.repo.find(live).await.unwrap().is_some());
        assert!(fx.parts.upload_dir(live).unwrap().exists());
        assert!(!fx.parts.upload_dir(orphan).unwrap().exists());
        assert_eq!(report.failed, 1);
        assert!(
            report
                .first_error
                .as_deref()
                .unwrap()
                .contains(&stuck.to_string())
        );
        assert!(report.resume_after.is_none_or(|at| at < stuck));

        // Skipped work is a pause with a reason, never a success.
        let resume_after = report.resume_after;
        match ResumableUploadsExpiry::outcome(report) {
            RunOutcome::PausedRetryable { reason, .. } => assert_eq!(reason, UNLINK_FAILED_REASON),
            other => panic!("expected a retryable pause, got {other:?}"),
        }

        // The operator fixes the disk and resumes from the cursor.
        tokio::fs::remove_file(&stuck_dir).await.unwrap();
        let report = job.sweep(resume_after, None).await.unwrap();
        assert_eq!(report.failed, 0);
        assert!(fx.repo.find(stuck).await.unwrap().is_none());
        assert!(matches!(
            ResumableUploadsExpiry::outcome(report),
            RunOutcome::Completed { .. }
        ));
        // The live upload is still resumable.
        assert_eq!(fx.patch(user, live, 5, b"67890").await.unwrap().offset, 10);

        fx.cleanup(user, drive).await;
    })
    .await;
}

/// Regression (2026-12-07): with the size cap gone, assembling a very
/// large upload can take longer than the stale threshold. The claim was
/// renewed only right before the write, so a client asking again after
/// 15 minutes took the claim over from a completion that was alive, and
/// that completion then discarded its work. A running completion now
/// renews its claim as it goes (`keep_claim`).
#[tokio::test]
async fn a_long_completion_keeps_its_claim_and_is_not_taken_over() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (user, _drive, root) = fx.seed(None).await;
        let id = fx
            .svc
            .create(user, fx.new_file(root, "long.bin", 4))
            .await
            .unwrap()
            .id;
        fx.patch(user, id, 0, b"long").await.unwrap();

        let mut ticket = fx.svc.begin_completion(user, id).await.unwrap().unwrap();
        // The assembly has been running for an hour (the row's clock is
        // moved back; the ticket follows it, as it is the same claim).
        let aged: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "UPDATE storage.resumable_uploads
                SET completing_since = completing_since - interval '1 hour'
              WHERE id = $1 RETURNING completing_since",
        )
        .bind(id)
        .fetch_one(fx.pool.as_ref())
        .await
        .unwrap();
        ticket.claimed_at = aged;

        // The heartbeat: the claim is fresh again...
        fx.svc.keep_claim(&mut ticket).await;
        assert!(
            ticket.claimed_at > aged,
            "the heartbeat must move the claim's clock"
        );
        // ...so a retry is told to wait instead of taking it over,
        assert!(matches!(
            fx.svc.begin_completion(user, id).await,
            Err(ResumableError::Completing)
        ));
        // ...and the long completion stores its file.
        let ingested = upload_ingest::ingest_stream_to_cas(
            upload_ingest::stream_from_files(ticket.part_paths.clone()),
            &fx.dedup,
            "long.bin",
            "application/octet-stream",
            usize::MAX,
            None,
        )
        .await
        .map_err(|e| panic!("ingest failed: {e:?}"))
        .unwrap();
        let done = fx
            .svc
            .finish_completion(ticket, ingested.stored(), "tester")
            .await
            .unwrap();
        assert_eq!(done.kind, SaveKind::Created);
        assert_eq!(
            fx.svc.status(user, id).await.unwrap().state,
            UploadState::Completed
        );
    })
    .await;
}

#[tokio::test]
async fn a_completion_that_was_cut_off_is_finished_once_not_twice() {
    in_tenant(async {
        let fx = Fx::new(limits()).await;
        let (user, drive, root) = fx.seed(None).await;
        let mut new = fx.new_file(root, "cut.bin", 6);
        // `rename` is the policy under which a second write would show:
        // it would produce "cut (2).bin".
        new.on_conflict = ConflictPolicy::Rename;
        let id = fx.svc.create(user, new).await.unwrap().id;
        fx.patch(user, id, 0, b"cutoff").await.unwrap();

        // A request claims the upload and writes the file, and the process
        // dies before it can record that: the row still says `completing`.
        let ticket = fx.svc.begin_completion(user, id).await.unwrap().unwrap();
        let written = {
            let ingested = upload_ingest::ingest_stream_to_cas(
                upload_ingest::stream_from_files(ticket.part_paths.clone()),
                &fx.dedup,
                "cut.bin",
                "application/octet-stream",
                usize::MAX,
                None,
            )
            .await
            .map_err(|e| panic!("ingest failed: {e:?}"))
            .unwrap();
            let file: Uuid = sqlx::query_scalar(
                "INSERT INTO storage.files
                     (name, drive_id, folder_id, blob_hash, size, created_by, updated_by)
                 VALUES ('cut.bin', $1, $2, $3, 6, $4, $4) RETURNING id",
            )
            .bind(drive)
            .bind(root)
            .bind(&ingested.hash)
            .bind(user)
            .fetch_one(fx.pool.as_ref())
            .await
            .unwrap();
            file
        };

        // While the claim is fresh nobody else may complete or cancel.
        assert!(matches!(
            fx.svc.begin_completion(user, id).await,
            Err(ResumableError::Completing)
        ));
        assert!(matches!(
            fx.svc.terminate(user, id).await,
            Err(ResumableError::Completing)
        ));

        // The claim goes stale (the dead request never renews it).
        sqlx::query(
            "UPDATE storage.resumable_uploads
                SET completing_since = completing_since - interval '1 hour' WHERE id = $1",
        )
        .bind(id)
        .execute(fx.pool.as_ref())
        .await
        .unwrap();

        // After the restart the next request takes the claim over and
        // adopts the file that is already there.
        let fx2 = fx.restarted().await;
        let done = fx2.complete(user, id).await.unwrap().unwrap();
        assert_eq!(done.file.id, written.to_string());
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM storage.files WHERE folder_id = $1 AND name LIKE 'cut%'",
        )
        .bind(root)
        .fetch_one(fx.pool.as_ref())
        .await
        .unwrap();
        assert_eq!(n, 1, "the upload must not be stored twice");
        assert_eq!(
            fx2.svc.status(user, id).await.unwrap().state,
            UploadState::Completed
        );

        fx.cleanup(user, drive).await;
    })
    .await;
}

/// The defaults Coleman chose on 2026-12-07: the same as OpenCloud.
fn opencloud_defaults() -> ResumableLimits {
    ResumableLimits {
        max_size: 0,
        ttl_secs: 3600,
        max_inflight_bytes_per_user: 0,
        max_inflight_bytes_per_tenant: 0,
    }
}

/// Stands in for the auth service: says what role a caller has.
struct Role(crate::domain::entities::user::UserRole);

impl crate::application::ports::authorization_ports::AdminCallerPort for Role {
    async fn admin_caller_flags(
        &self,
        _id: Uuid,
    ) -> Result<crate::domain::entities::user::UserFlags, crate::common::errors::DomainError> {
        Ok(crate::domain::entities::user::UserFlags {
            role: self.0,
            is_external: false,
            active: true,
            force_password_change: false,
            sessions_valid_from: None,
            revoked_session_ids: [].into(),
            tenant_id: DEFAULT_TENANT_ID,
            membership_active: true,
        })
    }
}

/// Pins the three defaults that changed to match OpenCloud. Before, a
/// declared length above 10 GB was refused (413), unfinished uploads were
/// capped at 20 GiB per user, and every accepted byte pushed the expiry
/// 24 h further out. A regression in any of the three would refuse or
/// mis-time a large video upload, so each is asserted here.
#[tokio::test]
async fn by_default_only_quota_bounds_an_upload_and_its_deadline_is_fixed_at_creation() {
    in_tenant(async {
        let fx = Fx::new(opencloud_defaults()).await;
        // The seeded user's quota is 1 TiB; the drive has none.
        let (user, drive, root) = fx.seed(None).await;

        // 600 GiB: far above the old size cap and the old budgets.
        fx.svc
            .create(user, fx.new_file(root, "film-1.mkv", 600 * GIB))
            .await
            .expect("no size cap by default");
        // A second one beside it: no budget for unfinished uploads.
        fx.svc
            .create(user, fx.new_file(root, "film-2.mkv", 300 * GIB))
            .await
            .expect("no cap on unfinished uploads by default");
        // The quota still binds.
        let over = fx
            .svc
            .create(user, fx.new_file(root, "film-3.mkv", 2048 * GIB))
            .await
            .unwrap_err();
        assert_eq!(kind_of(&over), Some(ErrorKind::QuotaExceeded));

        // The deadline is set once. Sending bytes does not move it.
        let created = fx
            .svc
            .create(user, fx.new_file(root, "clip.bin", 6))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let after_bytes = fx.patch(user, created.id, 0, b"abc").await.unwrap();
        assert_eq!(after_bytes.expires_at, created.expires_at);
        assert_eq!(
            fx.svc.status(user, created.id).await.unwrap().expires_at,
            created.expires_at
        );

        fx.cleanup(user, drive).await;
    })
    .await;
}

/// A tenant's administrators can see and remove unfinished uploads, and
/// nothing more: they cannot continue one, and a non-administrator gets
/// nothing from any of the three calls.
#[tokio::test]
async fn an_administrator_lists_and_removes_unfinished_uploads_but_cannot_continue_one() {
    use crate::domain::entities::user::UserRole;
    in_tenant(async {
        let fx = Fx::new(opencloud_defaults()).await;
        let (user, drive, root) = fx.seed(None).await;
        let authz = PgAclEngine::new(
            fx.pool.clone(),
            Arc::new(FolderDbRepository::new(fx.pool.clone())),
            Arc::new(FileBlobReadRepository::new(
                fx.pool.clone(),
                fx.dedup.clone(),
                Arc::new(FolderDbRepository::new(fx.pool.clone())),
            )),
            Arc::new(SubjectGroupPgRepository::new(fx.pool.clone())),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let admin = Uuid::new_v4();
        let (is_admin, is_user) = (Role(UserRole::Admin), Role(UserRole::User));

        let live = fx
            .svc
            .create(user, fx.new_file(root, "live.bin", 10))
            .await
            .unwrap()
            .id;
        fx.patch(user, live, 0, b"12345").await.unwrap();
        let aged = fx
            .svc
            .create(user, fx.new_file(root, "aged.bin", 10))
            .await
            .unwrap()
            .id;
        fx.patch(user, aged, 0, b"12345").await.unwrap();
        sqlx::query(
            "UPDATE storage.resumable_uploads SET expires_at = now() - interval '1 minute'
              WHERE id = $1",
        )
        .bind(aged)
        .execute(fx.pool.as_ref())
        .await
        .unwrap();

        // Not an administrator: refused, and nothing changes.
        let denied = fx
            .svc
            .list_unfinished_with_perms(admin, &is_user, &authz, None, None, 1000)
            .await
            .unwrap_err();
        assert_eq!(denied.kind, ErrorKind::AccessDenied);
        let denied = fx
            .svc
            .remove_unfinished_with_perms(admin, &is_user, &authz, live)
            .await
            .unwrap_err();
        assert_eq!(kind_of(&denied), Some(ErrorKind::AccessDenied));
        let denied = fx
            .svc
            .clear_expired_with_perms(admin, &is_user, &authz)
            .await
            .unwrap_err();
        assert_eq!(denied.kind, ErrorKind::AccessDenied);
        assert!(fx.repo.find(live).await.unwrap().is_some());
        assert!(fx.repo.find(aged).await.unwrap().is_some());

        // An administrator sees both, and the expiry filter tells them
        // apart. Other tests' rows share the table: only ours are judged.
        let ids = |expired| {
            let (svc, is_admin, authz) = (&fx.svc, &is_admin, &authz);
            async move {
                let mut all = Vec::new();
                let mut after = None;
                loop {
                    let page = svc
                        .list_unfinished_with_perms(admin, is_admin, authz, expired, after, 500)
                        .await
                        .unwrap();
                    after = page.last().map(|r| r.id);
                    let full = page.len() == 500;
                    all.extend(page.into_iter().map(|r| r.id));
                    if !full {
                        return all;
                    }
                }
            }
        };
        let all = ids(None).await;
        assert!(all.contains(&live) && all.contains(&aged));
        let expired = ids(Some(true)).await;
        assert!(expired.contains(&aged) && !expired.contains(&live));
        let unexpired = ids(Some(false)).await;
        assert!(unexpired.contains(&live) && !unexpired.contains(&aged));

        // Seeing is not continuing: the upload is still its creator's.
        let err = fx.patch(admin, live, 5, b"67890").await.unwrap_err();
        assert_eq!(kind_of(&err), Some(ErrorKind::NotFound));

        // Clearing expired uploads takes `aged` (bytes and row), not `live`.
        fx.svc
            .clear_expired_with_perms(admin, &is_admin, &authz)
            .await
            .unwrap();
        assert!(fx.repo.find(aged).await.unwrap().is_none());
        assert!(!fx.parts.upload_dir(aged).unwrap().exists());
        assert!(fx.repo.find(live).await.unwrap().is_some());

        // An upload a request is completing right now is left to it.
        fx.patch(user, live, 5, b"67890").await.unwrap();
        let ticket = fx.svc.begin_completion(user, live).await.unwrap().unwrap();
        assert!(matches!(
            fx.svc
                .remove_unfinished_with_perms(admin, &is_admin, &authz, live)
                .await,
            Err(ResumableError::Completing)
        ));
        fx.svc.abort_completion(&ticket).await;

        // Removing one: row and bytes go, and it is gone for good.
        fx.svc
            .remove_unfinished_with_perms(admin, &is_admin, &authz, live)
            .await
            .unwrap();
        assert!(fx.repo.find(live).await.unwrap().is_none());
        assert!(!fx.parts.upload_dir(live).unwrap().exists());
        let again = fx
            .svc
            .remove_unfinished_with_perms(admin, &is_admin, &authz, live)
            .await
            .unwrap_err();
        assert_eq!(kind_of(&again), Some(ErrorKind::NotFound));

        fx.cleanup(user, drive).await;
    })
    .await;
}

/// An upload whose content does not match the whole-file checksum its
/// creator declared never becomes a file, and leaves nothing behind.
#[tokio::test]
async fn an_upload_that_fails_its_declared_checksum_is_discarded_whole() {
    in_tenant(async {
        let fx = Fx::new(opencloud_defaults()).await;
        let (user, drive, root) = fx.seed(None).await;
        let id = fx
            .svc
            .create(user, fx.new_file(root, "damaged.bin", 5))
            .await
            .unwrap()
            .id;
        fx.patch(user, id, 0, b"12345").await.unwrap();
        let ticket = fx.svc.begin_completion(user, id).await.unwrap().unwrap();
        let ingested = upload_ingest::ingest_stream_to_cas(
            upload_ingest::stream_from_files(ticket.part_paths.clone()),
            &fx.dedup,
            "damaged.bin",
            "application/octet-stream",
            usize::MAX,
            None,
        )
        .await
        .map_err(|e| panic!("ingest failed: {e:?}"))
        .unwrap();
        fx.svc
            .reject_completion_checksum(&ticket, ingested.stored(), "sha1")
            .await;

        assert!(fx.repo.find(id).await.unwrap().is_none());
        assert!(!fx.parts.upload_dir(id).unwrap().exists());
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM storage.files WHERE folder_id = $1")
            .bind(root)
            .fetch_one(fx.pool.as_ref())
            .await
            .unwrap();
        assert_eq!(n, 0);

        fx.cleanup(user, drive).await;
    })
    .await;
}
