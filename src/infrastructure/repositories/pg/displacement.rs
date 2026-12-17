//! Setting an item aside so that another one can take its place.
//!
//! Every function here runs on the caller's connection, so a move or copy
//! that replaces something does it in ONE transaction: if the second half
//! fails, the rollback puts the first half back. Trashing and deleting on
//! their own go through the same statements.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::services::name_conflict::NameKind;
use crate::domain::services::placement::{Displaced, DisplacedFate};

/// How a move or copy transaction ended. Everything but `Done` has been
/// rolled back.
pub(super) enum Placed<T> {
    Done(T),
    /// The item to move or copy is gone (or went to the trash together with
    /// the item it was meant to replace).
    SourceGone,
    /// The folder it should go to is gone or in the trash.
    ParentGone(String),
    /// The item at the destination is not the one that was looked up, or
    /// this change would not land where that item is.
    SpotChanged,
    /// A folder cannot go into itself or one of its own subfolders.
    IntoItself,
}

impl<T> Placed<T> {
    pub(super) fn into_result(self, entity: &'static str, id: &str) -> Result<T, DomainError> {
        match self {
            Placed::Done(value) => Ok(value),
            Placed::SourceGone => Err(DomainError::not_found(entity, id)),
            Placed::ParentGone(parent) => Err(DomainError::not_found("Folder", parent)),
            Placed::SpotChanged => Err(DomainError::already_exists(
                entity,
                "the item at the destination changed in the meantime; nothing was replaced",
            )),
            Placed::IntoItself => Err(DomainError::new(
                ErrorKind::InvalidInput,
                entity,
                "Cannot move a folder into itself or one of its subfolders",
            )),
        }
    }
}

/// A live sibling already holds the name (`23505` on the per-folder unique
/// name indexes).
pub(super) fn is_name_taken(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

/// Locks the folder an item is about to go into and returns its drive.
/// `None` when the folder is gone or in the trash.
///
/// It stays locked until the transaction ends. Without that, the folder can
/// go to the trash in between: the item then sits in a trashed folder,
/// visible nowhere, and is deleted with it when the trash is emptied.
pub(super) async fn lock_parent(
    conn: &mut PgConnection,
    parent_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT drive_id FROM storage.folders
          WHERE id = $1 AND NOT is_trashed FOR NO KEY UPDATE",
    )
    .bind(parent_id)
    .fetch_optional(conn)
    .await
}

/// The other half of [`lock_parent`]: waits for everything that is on its
/// way into this folder or a folder below it, so that the NEXT statement
/// sees it. One statement cannot do both, its snapshot is older than its
/// wait. Locks in id order, like the tree-ETag flusher.
async fn lock_subtree(conn: &mut PgConnection, folder_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT id FROM storage.folders
          WHERE lpath <@ (SELECT lpath FROM storage.folders WHERE id = $1)
          ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(folder_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Takes `item` off its spot. `false` when it is no longer there; the
/// caller must then roll back.
pub(super) async fn set_aside(
    conn: &mut PgConnection,
    item: &Displaced,
    caller_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let lock = match item.kind {
        NameKind::File => {
            "SELECT folder_id, name FROM storage.files
              WHERE id = $1 AND NOT is_trashed FOR UPDATE"
        }
        NameKind::Folder => {
            "SELECT parent_id, name FROM storage.folders
              WHERE id = $1 AND NOT is_trashed FOR UPDATE"
        }
    };
    let spot = sqlx::query_as::<_, (Option<Uuid>, String)>(lock)
        .bind(item.id)
        .fetch_optional(&mut *conn)
        .await?;
    if !spot.is_some_and(|(parent_id, name)| item.sits_at(parent_id, &name)) {
        return Ok(false);
    }
    match (item.kind, item.fate) {
        (NameKind::File, DisplacedFate::Trash) => trash_file(conn, item.id, caller_id).await,
        (NameKind::File, DisplacedFate::Delete) => delete_file(conn, item.id).await,
        (NameKind::Folder, DisplacedFate::Trash) => trash_folder(conn, item.id, caller_id).await,
        (NameKind::Folder, DisplacedFate::Delete) => delete_folder(conn, item.id).await,
    }
}

/// Moves one file to the trash. `false` when there is no such live file.
pub(super) async fn trash_file(
    conn: &mut PgConnection,
    file_id: Uuid,
    caller_id: Uuid,
) -> Result<bool, sqlx::Error> {
    // §14: `updated_by = $2` (caller_id), see `relocate_file`.
    let result = sqlx::query(
        r#"
        UPDATE storage.files
           SET is_trashed = TRUE,
               trashed_at = NOW(),
               original_folder_id = folder_id,
               updated_at = NOW(),
               updated_by = $2
         WHERE id = $1 AND NOT is_trashed
        "#,
    )
    .bind(file_id)
    .bind(caller_id)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Deletes one file row for good. The trigger `trg_files_decrement_blob_ref`
/// releases its content; `garbage_collect()` cleans up what nothing uses.
pub(super) async fn delete_file(
    conn: &mut PgConnection,
    file_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM storage.files WHERE id = $1")
        .bind(file_id)
        .execute(conn)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Moves a folder and everything in it to the trash. Needs a transaction.
pub(super) async fn trash_folder(
    conn: &mut PgConnection,
    folder_id: Uuid,
    caller_id: Uuid,
) -> Result<bool, sqlx::Error> {
    lock_subtree(&mut *conn, folder_id).await?;
    // Soft-delete the whole subtree in one statement: the root flips
    // `is_trashed` and records `original_parent_id` so restore knows
    // where to put it back; every descendant (folder or file) that
    // wasn't already in trash flips `is_trashed` too but leaves the
    // `original_*` column NULL. That NULL is the marker the restore
    // path uses to tell "cascade-trashed with the root" from
    // "independently trashed earlier" — the latter must stay in
    // trash even when the root is restored.
    //
    // Without this cascade, descendants used to remain `is_trashed = false`
    // and stay directly addressable by their full path (PROPFIND on
    // `/g9-tree/file.txt` still resolved 207 even though the parent
    // collection was gone) — a class of data-integrity drift that
    // confused desktop-sync tree walks.
    //
    // §14: all three CTE branches stamp `updated_by = $2`
    // (caller_id). The cascade is "the caller trashed this
    // subtree", not "each owner trashed their own row".
    let roots = sqlx::query_scalar::<_, i64>(
        r#"
        WITH trash_root AS (
            UPDATE storage.folders
               SET is_trashed = TRUE,
                   trashed_at = NOW(),
                   original_parent_id = parent_id,
                   updated_at = NOW(),
                   updated_by = $2
             WHERE id = $1 AND NOT is_trashed
            RETURNING id, lpath
        ),
        trash_descendant_folders AS (
            UPDATE storage.folders f
               SET is_trashed = TRUE,
                   trashed_at = NOW(),
                   updated_at = NOW(),
                   updated_by = $2
              FROM trash_root tr
             WHERE f.lpath <@ tr.lpath
               AND f.id != tr.id
               AND NOT f.is_trashed
            RETURNING 1
        ),
        trash_descendant_files AS (
            UPDATE storage.files fi
               SET is_trashed = TRUE,
                   trashed_at = NOW(),
                   updated_at = NOW(),
                   updated_by = $2
              FROM trash_root tr
              JOIN storage.folders f ON f.lpath <@ tr.lpath
             WHERE fi.folder_id = f.id
               AND NOT fi.is_trashed
            RETURNING 1
        )
        SELECT COUNT(*) FROM trash_root
        "#,
    )
    .bind(folder_id)
    .bind(caller_id)
    .fetch_one(conn)
    .await?;
    Ok(roots > 0)
}

/// Deletes a folder and everything in it for good. Needs a transaction.
pub(super) async fn delete_folder(
    conn: &mut PgConnection,
    folder_id: Uuid,
) -> Result<bool, sqlx::Error> {
    lock_subtree(&mut *conn, folder_id).await?;
    // Files first: their delete trigger releases the content. Uses the
    // GiST-indexed ltree `<@` operator — O(log N) vs the O(depth × N)
    // recursive CTE it replaces.
    sqlx::query(
        "DELETE FROM storage.files
          WHERE folder_id IN (
              SELECT id FROM storage.folders
               WHERE lpath <@ (SELECT lpath FROM storage.folders WHERE id = $1)
          )",
    )
    .bind(folder_id)
    .execute(&mut *conn)
    .await?;
    // CASCADE removes the subfolders.
    let result = sqlx::query("DELETE FROM storage.folders WHERE id = $1")
        .bind(folder_id)
        .execute(conn)
        .await?;
    Ok(result.rows_affected() > 0)
}

// Replacing the destination, moving and renaming used to be separate commits,
// destination first. `MOVE x.txt` onto `b/y.txt` while `b` had an `x.txt` of
// its own then failed half-way: the caller got a 409 and `y.txt` was gone for
// good. These tests make each operation fail AFTER the destination was set
// aside, and compare every row below the test's folder with what was there
// before.
#[cfg(all(test, feature = "integration_tests"))]
#[allow(dead_code)]
mod replacement_tests {
    use std::sync::Arc;

    use moka::sync::Cache;
    use sqlx::PgPool;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use uuid::Uuid;

    use crate::application::ports::storage_ports::FileWritePort;
    use crate::common::errors::{DomainError, ErrorKind};
    use crate::domain::repositories::folder_repository::FolderRepository;
    use crate::domain::services::name_conflict::NameKind;
    use crate::domain::services::placement::{Displaced, DisplacedFate, Relocation};
    use crate::infrastructure::repositories::pg::file_blob_write_repository::FileBlobWriteRepository;
    use crate::infrastructure::repositories::pg::folder_db_repository::FolderDbRepository;
    use crate::infrastructure::repositories::pg::transaction_utils::retry_on_deadlock;
    use crate::infrastructure::services::blob_handler::BlobHandler;
    use crate::integration_test_support::{ensure_clean_test_db, seeded_drive, test_db_url};

    const FATES: [DisplacedFate; 2] = [DisplacedFate::Trash, DisplacedFate::Delete];
    const KINDS: [NameKind; 2] = [NameKind::File, NameKind::Folder];

    /// One folder per test, with everything the test does inside it.
    struct World {
        pool: Arc<PgPool>,
        files: FileBlobWriteRepository,
        folders: FolderDbRepository,
        user: Uuid,
        drive: Uuid,
        top: Uuid,
    }

    impl World {
        async fn new(tag: &str) -> Self {
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect(&test_db_url())
                .await
                .expect("connect to test DB — run tests/common/spawn-db.sh first");
            ensure_clean_test_db(&pool).await;
            let (user, drive, root) = seeded_drive(&pool).await;
            let name = format!("rust-test-displace-{tag}");
            // A failed assertion skips the cleanup at the end; take the rows
            // of an earlier run away before seeding.
            retry_on_deadlock("test.clear", || {
                sqlx::query("DELETE FROM storage.folders WHERE name = $1 AND parent_id = $2")
                    .bind(&name)
                    .bind(root)
                    .execute(&pool)
            })
            .await
            .expect("clear fixtures");
            let pool = Arc::new(pool);
            let mut world = Self {
                files: FileBlobWriteRepository::new(
                    pool.clone(),
                    Arc::new(BlobHandler::new_stub()),
                    Cache::builder().max_capacity(64).build(),
                ),
                folders: FolderDbRepository::new(pool.clone()),
                pool,
                user,
                drive,
                top: root,
            };
            world.top = world.item(NameKind::Folder, root, &name).await;
            world
        }

        /// A file with one old version, or a folder with one file in it.
        ///
        /// Seeded and cleared with the retry every write of the server has:
        /// the ETag trigger locks the folders above, which all tests share,
        /// and Postgres now and then picks one of them as a deadlock victim.
        async fn item(&self, kind: NameKind, parent: Uuid, name: &str) -> Uuid {
            match kind {
                NameKind::File => self.file(parent, name).await,
                NameKind::Folder => {
                    let id: Uuid = retry_on_deadlock("test.folder", || {
                        sqlx::query_scalar(
                            "INSERT INTO storage.folders
                                 (name, parent_id, drive_id, created_by, updated_by)
                             VALUES ($1, $2, $3, $4, $4) RETURNING id",
                        )
                        .bind(name)
                        .bind(parent)
                        .bind(self.drive)
                        .bind(self.user)
                        .fetch_one(self.pool.as_ref())
                    })
                    .await
                    .expect("seed folder");
                    self.file(id, "inside.txt").await;
                    id
                }
            }
        }

        async fn file(&self, parent: Uuid, name: &str) -> Uuid {
            let id: Uuid = retry_on_deadlock("test.file", || {
                sqlx::query_scalar(
                    "INSERT INTO storage.files
                         (name, folder_id, drive_id, blob_hash, size, mime_type,
                          created_by, updated_by, content_modified_by)
                     VALUES ($1, $2, $3, $4, 3, 'text/plain', $5, $5, $5)
                     RETURNING id",
                )
                .bind(name)
                .bind(parent)
                .bind(self.drive)
                .bind("a".repeat(64))
                .bind(self.user)
                .fetch_one(self.pool.as_ref())
            })
            .await
            .expect("seed file");
            sqlx::query(
                "INSERT INTO storage.file_versions
                     (file_id, tenant_id, blob_hash, size, mime_type, content_modified_at)
                 SELECT id, tenant_id, $2, 1, mime_type, NOW()
                   FROM storage.files WHERE id = $1",
            )
            .bind(id)
            .bind("b".repeat(64))
            .execute(self.pool.as_ref())
            .await
            .expect("seed version");
            id
        }

        async fn trash(&self, kind: NameKind, id: Uuid) {
            let id = id.to_string();
            match kind {
                NameKind::File => self.files.move_to_trash(&id, self.user).await,
                NameKind::Folder => self.folders.move_to_trash(&id, self.user).await,
            }
            .expect("trash");
        }

        /// Every column of every file, version and folder below the test's
        /// folder. Two equal snapshots mean: nothing happened.
        async fn snapshot(&self) -> Vec<String> {
            sqlx::query_scalar(
                "WITH tree AS (
                     SELECT d.* FROM storage.folders d
                       JOIN storage.folders t ON d.lpath <@ t.lpath
                      WHERE t.id = $1)
                 SELECT to_jsonb(tree)::text FROM tree
                 UNION ALL
                 SELECT to_jsonb(f)::text FROM storage.files f
                  WHERE f.folder_id IN (SELECT id FROM tree)
                 UNION ALL
                 SELECT to_jsonb(v)::text FROM storage.file_versions v
                   JOIN storage.files f ON f.id = v.file_id
                  WHERE f.folder_id IN (SELECT id FROM tree)
                 ORDER BY 1",
            )
            .bind(self.top)
            .fetch_all(self.pool.as_ref())
            .await
            .expect("snapshot")
        }

        /// `(id, parent, name, trashed, versions)`; `None` when the row is
        /// gone.
        async fn row(&self, kind: NameKind, id: Uuid) -> Option<(Uuid, String, bool, i64)> {
            sqlx::query_as(match kind {
                NameKind::File => {
                    "SELECT f.folder_id, f.name, f.is_trashed,
                            (SELECT COUNT(*) FROM storage.file_versions v WHERE v.file_id = f.id)
                       FROM storage.files f WHERE f.id = $1"
                }
                NameKind::Folder => {
                    "SELECT d.parent_id, d.name, d.is_trashed,
                            (SELECT COUNT(*) FROM storage.files f
                               JOIN storage.file_versions v ON v.file_id = f.id
                              WHERE f.folder_id = d.id AND f.is_trashed = d.is_trashed)
                       FROM storage.folders d WHERE d.id = $1"
                }
            })
            .bind(id)
            .fetch_optional(self.pool.as_ref())
            .await
            .expect("read row")
        }

        async fn done(self) {
            retry_on_deadlock("test.cleanup", || {
                sqlx::query("DELETE FROM storage.folders WHERE id = $1")
                    .bind(self.top)
                    .execute(self.pool.as_ref())
            })
            .await
            .expect("cleanup");
        }

        fn displaced(
            &self,
            kind: NameKind,
            id: Uuid,
            parent: Uuid,
            name: &str,
            fate: DisplacedFate,
        ) -> Displaced {
            Displaced {
                kind,
                id,
                parent_id: parent,
                name: name.to_string(),
                fate,
            }
        }

        async fn run(
            &self,
            op: Op,
            source: Uuid,
            parent: Uuid,
            name: &str,
            displaced: Option<&Displaced>,
        ) -> Result<String, DomainError> {
            let id = source.to_string();
            let to = Relocation::at(parent, name);
            let at = (Some(parent.to_string()), name.to_string());
            match op {
                Op::MoveFile => self
                    .files
                    .relocate_file(&id, &to, displaced, self.user)
                    .await
                    .map(|f| f.id().to_string()),
                Op::MoveFolder => self
                    .folders
                    .relocate_folder(&id, &to, displaced, self.user)
                    .await
                    .map(|f| f.id().to_string()),
                Op::CopyFile => self
                    .files
                    .copy_file(&id, at.0, Some(&at.1), displaced, self.user)
                    .await
                    .map(|f| f.id().to_string()),
                Op::CopyTree => self
                    .files
                    .copy_folder_tree(&id, at.0, Some(at.1), displaced, self.user)
                    .await
                    .map(|r| r.new_root_folder_id),
                Op::CopyAlone => {
                    let parent = parent.to_string();
                    let displaced = displaced.expect("only ever replaces");
                    self.folders
                        .copy_folder_alone(&id, &parent, name, displaced, self.user)
                        .await
                        .map(|f| f.id().to_string())
                }
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Op {
        MoveFile,
        MoveFolder,
        CopyFile,
        CopyTree,
        /// DAV COPY of a folder with `Depth: 0`.
        CopyAlone,
    }

    impl Op {
        const ALL: [Op; 5] = [
            Op::MoveFile,
            Op::MoveFolder,
            Op::CopyFile,
            Op::CopyTree,
            Op::CopyAlone,
        ];

        fn kind(self) -> NameKind {
            match self {
                Op::MoveFile | Op::CopyFile => NameKind::File,
                Op::MoveFolder | Op::CopyTree | Op::CopyAlone => NameKind::Folder,
            }
        }

        fn moves(self) -> bool {
            matches!(self, Op::MoveFile | Op::MoveFolder)
        }
    }

    fn other(kind: NameKind) -> NameKind {
        match kind {
            NameKind::File => NameKind::Folder,
            NameKind::Folder => NameKind::File,
        }
    }

    /// The reported case: `x` goes onto `b/y` while `b` has an `x` of its
    /// own. It never was a conflict, and the bystander stays as it is.
    #[tokio::test]
    async fn replacing_works_although_the_old_name_is_taken_there() {
        let w = World::new("works").await;
        for op in Op::ALL {
            for replaced_kind in KINDS {
                for fate in FATES {
                    let case = format!("{op:?} over {replaced_kind:?}, {fate:?}");
                    let b = w.item(NameKind::Folder, w.top, &case).await;
                    let x = w.item(op.kind(), w.top, "x").await;
                    let bystander = w.item(op.kind(), b, "x").await;
                    let y = w.item(replaced_kind, b, "y").await;

                    let displaced = w.displaced(replaced_kind, y, b, "y", fate);
                    let placed = w.run(op, x, b, "y", Some(&displaced)).await.expect(&case);
                    let placed: Uuid = placed.parse().expect("uuid");

                    let seen = w.row(op.kind(), placed).await.expect(&case);
                    assert_eq!((seen.0, seen.1.as_str(), seen.2), (b, "y", false), "{case}");
                    assert_eq!(placed == x, op.moves(), "{case}");
                    // What was inside came along, except with `Depth: 0`.
                    let versions = i64::from(op != Op::CopyAlone && op != Op::CopyFile);
                    if op.kind() == NameKind::Folder && op.moves() || op == Op::CopyAlone {
                        assert_eq!(seen.3, versions, "{case}");
                    }
                    // In the trash with its versions, or gone: nothing else.
                    let kept = (fate == DisplacedFate::Trash).then(|| (b, "y".into(), true, 1));
                    assert_eq!(w.row(replaced_kind, y).await, kept, "{case}");
                    let stays = Some((b, "x".into(), false, 1));
                    assert_eq!(w.row(op.kind(), bystander).await, stays, "{case}");

                    if !op.moves() {
                        w.trash(op.kind(), x).await;
                    }
                }
            }
        }
        w.done().await;
    }

    /// The database refuses the new name AFTER the old item was set aside: a
    /// file and a folder may share a name, so freeing one of them does not
    /// free the name for the other kind.
    #[tokio::test]
    async fn a_taken_name_puts_the_replaced_item_back() {
        let w = World::new("taken").await;
        for op in Op::ALL {
            let case = format!("{op:?}");
            let b = w.item(NameKind::Folder, w.top, &case).await;
            let x = w.item(op.kind(), b, "x").await;
            let y = w.item(other(op.kind()), b, "y").await;
            w.item(op.kind(), b, "y").await;
            let before = w.snapshot().await;
            for fate in FATES {
                let displaced = w.displaced(other(op.kind()), y, b, "y", fate);
                let err = w.run(op, x, b, "y", Some(&displaced)).await.unwrap_err();
                assert_eq!(err.kind, ErrorKind::AlreadyExists, "{case}, {fate:?}");
                assert_eq!(w.snapshot().await, before, "{case}, {fate:?}");
            }
        }
        w.done().await;
    }

    /// Somebody else trashed the source between the lookup and the move, or
    /// the folder it goes to is not there.
    #[tokio::test]
    async fn a_vanished_source_or_parent_puts_the_replaced_item_back() {
        let w = World::new("gone").await;
        for op in Op::ALL {
            let case = format!("{op:?}");
            let b = w.item(NameKind::Folder, w.top, &case).await;
            let gone = w.item(op.kind(), b, "gone").await;
            w.trash(op.kind(), gone).await;
            let x = w.item(op.kind(), b, "x").await;
            let y = w.item(op.kind(), b, "y").await;
            let before = w.snapshot().await;
            for fate in FATES {
                let displaced = w.displaced(op.kind(), y, b, "y", fate);
                let err = w.run(op, gone, b, "y", Some(&displaced)).await.unwrap_err();
                assert_eq!(err.kind, ErrorKind::NotFound, "{case}, {fate:?}");
                assert_eq!(w.snapshot().await, before, "{case}, {fate:?}");

                let nowhere = Uuid::new_v4();
                w.run(op, x, nowhere, "y", Some(&displaced))
                    .await
                    .unwrap_err();
                assert_eq!(w.snapshot().await, before, "{case}, {fate:?}");
            }
        }
        w.done().await;
    }

    /// The item that was looked up is renamed before the move runs, or the
    /// change would not land where that item is. Both would cost the user a
    /// file that nobody asked to replace.
    #[tokio::test]
    async fn only_the_item_on_the_exact_spot_is_replaced() {
        let w = World::new("spot").await;
        for op in Op::ALL {
            let case = format!("{op:?}");
            let b = w.item(NameKind::Folder, w.top, &case).await;
            let x = w.item(op.kind(), b, "x").await;
            let y = w.item(op.kind(), b, "renamed").await;
            let before = w.snapshot().await;
            for fate in FATES {
                let stale = w.displaced(op.kind(), y, b, "y", fate);
                let err = w.run(op, x, b, "y", Some(&stale)).await.unwrap_err();
                assert_eq!(err.kind, ErrorKind::AlreadyExists, "{case}, {fate:?}");
                assert_eq!(w.snapshot().await, before, "{case}, {fate:?}");

                let elsewhere = w.displaced(op.kind(), y, b, "renamed", fate);
                let err = w.run(op, x, b, "new", Some(&elsewhere)).await.unwrap_err();
                assert_eq!(err.kind, ErrorKind::AlreadyExists, "{case}, {fate:?}");
                assert_eq!(w.snapshot().await, before, "{case}, {fate:?}");
            }
        }
        w.done().await;
    }

    /// Two spellings of one path made `COPY` with `Depth: 0` replace its own
    /// source, or a folder around it, with an empty one.
    #[tokio::test]
    async fn an_empty_copy_never_replaces_its_source() {
        let w = World::new("self").await;
        let b = w.item(NameKind::Folder, w.top, "b").await;
        let inner = w.item(NameKind::Folder, b, "inner").await;
        let before = w.snapshot().await;
        for source in [b, inner] {
            for fate in FATES {
                let displaced = w.displaced(NameKind::Folder, b, w.top, "b", fate);
                let err = w
                    .run(Op::CopyAlone, source, w.top, "b", Some(&displaced))
                    .await
                    .unwrap_err();
                assert_eq!(err.kind, ErrorKind::NotFound, "{fate:?}");
                assert_eq!(w.snapshot().await, before, "{fate:?}");
            }
        }
        w.done().await;
    }

    /// An item that lands in a trashed folder is visible nowhere, and goes
    /// for good with the folder when the trash is emptied. Copies of files
    /// and folders did not look.
    #[tokio::test]
    async fn nothing_goes_into_a_trashed_folder() {
        let w = World::new("trashed-parent").await;
        for op in Op::ALL {
            // Has to replace something, which cannot be in a trashed folder.
            if op == Op::CopyAlone {
                continue;
            }
            let case = format!("{op:?}");
            let b = w.item(NameKind::Folder, w.top, &case).await;
            let x = w.item(op.kind(), w.top, &format!("x {case}")).await;
            w.trash(NameKind::Folder, b).await;
            let before = w.snapshot().await;
            let err = w.run(op, x, b, "y", None).await.unwrap_err();
            assert_eq!(err.kind, ErrorKind::NotFound, "{case}");
            assert_eq!(w.snapshot().await, before, "{case}");
        }
        w.done().await;
    }

    /// The same, with the folder going to the trash while the move runs: the
    /// trash statement did not see the item that was still on its way, and
    /// left it live inside the trashed folder.
    #[tokio::test]
    async fn an_item_on_its_way_into_a_folder_goes_to_the_trash_with_it() {
        let w = World::new("on-its-way").await;
        for depth in ["b", "b/sub"] {
            let b = w
                .item(NameKind::Folder, w.top, depth.trim_end_matches("/sub"))
                .await;
            let target = match depth {
                "b" => b,
                _ => w.item(NameKind::Folder, b, "sub").await,
            };
            let x = w.item(NameKind::File, w.top, "x").await;

            let mut moving = w.pool.begin().await.expect("begin");
            super::lock_parent(&mut moving, target).await.expect("lock");
            sqlx::query("UPDATE storage.files SET folder_id = $1 WHERE id = $2")
                .bind(target)
                .bind(x)
                .execute(&mut *moving)
                .await
                .expect("move");
            let commit_later = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                moving.commit().await.expect("commit");
            };
            tokio::join!(w.trash(NameKind::Folder, b), commit_later);

            let (parent, _, trashed, _) = w.row(NameKind::File, x).await.expect("x");
            assert_eq!((parent, trashed), (target, true), "{depth}");
        }
        w.done().await;
    }

    /// The other way round: the move waits for the trash and is refused.
    #[tokio::test]
    async fn a_move_into_a_folder_that_is_being_trashed_is_refused() {
        let w = World::new("being-trashed").await;
        for op in [Op::MoveFile, Op::MoveFolder, Op::CopyFile, Op::CopyTree] {
            let case = format!("{op:?}");
            let b = w.item(NameKind::Folder, w.top, &case).await;
            let x = w.item(op.kind(), w.top, &format!("x {case}")).await;
            let mut trashing = w.pool.begin().await.expect("begin");
            assert!(
                super::trash_folder(&mut trashing, b, w.user)
                    .await
                    .expect("trash")
            );
            let commit_later = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                trashing.commit().await.expect("commit");
            };
            let (moved, ()) = tokio::join!(w.run(op, x, b, "y", None), commit_later);
            assert_eq!(moved.unwrap_err().kind, ErrorKind::NotFound, "{case}");
            let row = w.row(op.kind(), x).await.expect("x");
            assert_eq!((row.0, row.2), (w.top, false), "{case}");
        }
        w.done().await;
    }

    /// `PUT /api/folders/{a}/move` into `a/b/c` answered 200 and cut the
    /// folder off from its drive: it and everything in it was unreachable.
    #[tokio::test]
    async fn a_folder_never_goes_into_its_own_subfolders() {
        let w = World::new("cycle").await;
        let a = w.item(NameKind::Folder, w.top, "a").await;
        let b = w.item(NameKind::Folder, a, "b").await;
        let c = w.item(NameKind::Folder, b, "c").await;
        let before = w.snapshot().await;
        for parent in [a, b, c] {
            let to = Relocation::to_folder(Some(parent.to_string()));
            let err = w
                .folders
                .relocate_folder(&a.to_string(), &to, None, w.user)
                .await
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput);
            assert_eq!(w.snapshot().await, before);
        }
        w.done().await;
    }

    /// Two moves that are fine on their own, and a loop together.
    #[tokio::test]
    async fn two_folders_moved_into_each_other_do_not_form_a_loop() {
        let w = World::new("loop").await;
        for round in 0..10 {
            let a = w.item(NameKind::Folder, w.top, &format!("a{round}")).await;
            let b = w.item(NameKind::Folder, w.top, &format!("b{round}")).await;
            let (into_a, into_b) = (
                Relocation::to_folder(Some(a.to_string())),
                Relocation::to_folder(Some(b.to_string())),
            );
            let (a_id, b_id) = (a.to_string(), b.to_string());
            let (first, second) = tokio::join!(
                w.folders.relocate_folder(&a_id, &into_b, None, w.user),
                w.folders.relocate_folder(&b_id, &into_a, None, w.user),
            );
            assert_eq!(
                [first.is_ok(), second.is_ok()]
                    .iter()
                    .filter(|ok| **ok)
                    .count(),
                1,
                "{first:?} / {second:?}"
            );
            let reachable: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM storage.folders d JOIN storage.folders t ON d.lpath <@ t.lpath
                  WHERE t.id = $1 AND d.id IN ($2, $3)",
            )
            .bind(w.top)
            .bind(a)
            .bind(b)
            .fetch_one(w.pool.as_ref())
            .await
            .expect("count");
            assert_eq!(reachable, 2, "both folders still hang off the drive");
        }
        w.done().await;
    }

    /// Deleting a folder emptied it in one commit and removed it in another.
    /// A lock that only the second step runs into makes it fail in between.
    #[tokio::test]
    async fn a_failed_folder_delete_leaves_the_content() {
        let w = World::new("delete").await;
        let a = w.item(NameKind::Folder, w.top, "a").await;
        let before = w.snapshot().await;

        let impatient: PgConnectOptions = test_db_url().parse().expect("url");
        let impatient = PgPoolOptions::new()
            .connect_with(impatient.options([("lock_timeout", "200ms")]))
            .await
            .expect("connect");
        let mut reader = w.pool.begin().await.expect("begin");
        sqlx::query("SELECT 1 FROM storage.folders WHERE id = $1 FOR KEY SHARE")
            .bind(a)
            .execute(&mut *reader)
            .await
            .expect("lock");
        FolderDbRepository::new(Arc::new(impatient))
            .delete_folder(&a.to_string())
            .await
            .unwrap_err();
        reader.rollback().await.expect("rollback");
        assert_eq!(w.snapshot().await, before);

        w.folders
            .delete_folder(&a.to_string())
            .await
            .expect("delete");
        assert_eq!(w.row(NameKind::Folder, a).await, None);
        w.done().await;
    }
}
