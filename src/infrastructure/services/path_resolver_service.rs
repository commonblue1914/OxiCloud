//! Single-query WebDAV path resolver.
//!
//! Replaces the double-query pattern (`get_folder_by_path` + `get_file_by_path`)
//! with a single `UNION ALL` query that returns the first match.  PostgreSQL's
//! `Append` node short-circuits on `LIMIT 1`, so if the folder branch matches
//! the file branches are never executed.
//!
//! ── Why the file lookup is two branches, not one ────────────────────────
//! A file is looked up by its parent folder's path and its own name. An
//! earlier form did that in ONE branch, `files LEFT JOIN folders` filtered
//! by `(($3 = '' AND fi.folder_id IS NULL) OR fo.path = $3)`. The `OR`
//! spans both tables, so Postgres can only reach `storage.files` through
//! `fi.name = $2` or `fi.drive_id = $4`, never through the parent folder.
//! With the parameter values in hand (a custom plan) that is a cheap probe,
//! but every execution re-plans it (~0.3 ms). Once Postgres switches the
//! prepared statement to its generic plan, it picks a bitmap scan of the
//! `idx_files_name_trgm` GIN index for `fi.name = $2`, whose cost grows with
//! every file on the server: 0.7-1.0 ms per lookup at 72k files, and the
//! single largest cost of a WebDAV download in the Dec 2026 benchmark
//! (99.8% of database time).
//!
//! The file lookup is now a nested-file branch, which finds the parent
//! folder by `(drive_id, path)` (`idx_folders_drive_path`) and then probes
//! that one folder for the name, and a root-file branch gated by the
//! one-time filter `$3 = ''`. Both plan modes take the same index path.
//! At 10k users (10,001 drives, 300k files, one 20k-folder drive) a
//! download's lookup took 1.7-13 ms under the generic plan (and 3.3 ms
//! under a custom one in the large drive); it now takes 0.07-0.10 ms in
//! either plan. `resolver_plan_tests` pins the plan shape and
//! every lookup case.

use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

use crate::application::dtos::display_helpers::{ResourceCategory, category_for, intern_mime};
use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::folder_dto::FolderDto;
use crate::application::dtos::timestamp_helpers::epoch_to_datetime;
use crate::common::errors::DomainError;
use crate::domain::entities::file::File;
use crate::domain::entities::folder::Folder;

/// Result of resolving a WebDAV path — either a folder or a file.
#[derive(Debug, Clone)]
pub enum ResolvedResource {
    Folder(FolderDto),
    File(FileDto),
}

/// The rows a path can name, in priority order: the folder AT the path,
/// then a file inside the parent folder, then a file at the drive root.
/// Both [`PathResolverService::resolve_path_in_drive`] and
/// [`PathResolverService::exists_in_drive`] wrap it, so the two can never
/// disagree about what exists.
///
/// Binds: `$1` the whole path, `$2` its last segment, `$3` the parent
/// folder's path (`''` for a top-level name), `$4` the drive.
///
/// The nested-file branch also requires `fo.drive_id = $4`. That changes no
/// result: a file always carries its parent folder's drive (the insert
/// derives it from the parent, and `cascade_folder_path` rewrites a moved
/// subtree's files). It lets `idx_folders_drive_path` find the one parent
/// folder, where `path` alone matches that folder in every drive (every
/// drive's root is named `Personal`). The parent folder is deliberately
/// NOT filtered on `is_trashed`, exactly as before the split.
macro_rules! path_candidates_sql {
    () => {
        r#"
        SELECT 'folder'::text       AS resource_type,
               fo.id::text          AS id,
               fo.name,
               fo.path,
               fo.parent_id::text   AS parent_id,
               fo.drive_id,
               EXTRACT(EPOCH FROM fo.created_at)::bigint AS created_at,
               EXTRACT(EPOCH FROM fo.content_modified_at)::bigint AS content_modified_at,
               NULL::bigint         AS size,
               NULL::text           AS mime_type,
               NULL::text           AS folder_id,
               NULL::text           AS blob_hash,
               EXTRACT(EPOCH FROM fo.tree_modified_at)::bigint AS tree_modified_at
          FROM storage.folders fo
         WHERE fo.path = $1 AND NOT fo.is_trashed
           AND fo.drive_id = $4

        UNION ALL

        SELECT 'file'::text,
               fi.id::text,
               fi.name,
               CASE WHEN fo.path != '' THEN fo.path || '/' || fi.name
                    ELSE fi.name
               END,
               NULL::text,
               fi.drive_id,
               EXTRACT(EPOCH FROM fi.created_at)::bigint,
               EXTRACT(EPOCH FROM fi.content_modified_at)::bigint,
               fi.size,
               fi.mime_type,
               fi.folder_id::text,
               fi.blob_hash,
               NULL::bigint
          FROM storage.folders fo
         CROSS JOIN LATERAL (
               SELECT f.id, f.name, f.drive_id, f.created_at,
                      f.content_modified_at, f.size, f.mime_type,
                      f.folder_id, f.blob_hash
                 FROM storage.files f
                WHERE f.folder_id = fo.id
                  AND f.name = $2
                  AND NOT f.is_trashed
                  AND f.drive_id = $4
                -- Changes no result: `idx_files_unique_name_in_folder`
                -- allows one live file per name in a folder. It keeps this
                -- a per-folder probe that Postgres cannot flatten into a
                -- join and turn around, which it otherwise does when common
                -- names and paths skew its estimates (`f011.bin` under
                -- `Personal/bench/dl` in each of 10k drives).
                LIMIT 1
               ) fi
         WHERE fo.path = $3
           AND fo.drive_id = $4

        UNION ALL

        SELECT 'file'::text,
               fi.id::text,
               fi.name,
               fi.name,
               NULL::text,
               fi.drive_id,
               EXTRACT(EPOCH FROM fi.created_at)::bigint,
               EXTRACT(EPOCH FROM fi.content_modified_at)::bigint,
               fi.size,
               fi.mime_type,
               fi.folder_id::text,
               fi.blob_hash,
               NULL::bigint
          FROM storage.files fi
         WHERE $3 = ''
           AND fi.folder_id IS NULL
           AND fi.name = $2
           AND NOT fi.is_trashed
           AND fi.drive_id = $4
        "#
    };
}

/// First match of [`path_candidates_sql`], with every column the DTOs need.
const RESOLVE_PATH_SQL: &str = concat!(
    "SELECT resource_type, id, name, path, parent_id, drive_id,
            created_at, content_modified_at, size, mime_type, folder_id,
            blob_hash, tree_modified_at
       FROM (",
    path_candidates_sql!(),
    ") sub
      LIMIT 1"
);

/// Whether [`path_candidates_sql`] has any row.
const PATH_EXISTS_SQL: &str = concat!(
    "SELECT EXISTS (SELECT 1 FROM (",
    path_candidates_sql!(),
    ") sub)"
);

/// Split a drive-relative path into the binds of [`path_candidates_sql`]:
/// `(path, last segment, parent folder path)`. `None` for an empty path.
fn path_lookup_binds(path: &str) -> Option<(&str, &str, String)> {
    let path = path.trim_start_matches('/').trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let (filename, parents) = segments.split_last()?;
    Some((path, *filename, parents.join("/")))
}

/// Resolves a WebDAV path to a folder or file in a single SQL round-trip.
pub struct PathResolverService {
    pool: Arc<PgPool>,
}

impl PathResolverService {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    /// Resolve `path` to a folder or file **within the given drive**.
    ///
    /// Filters on `fo.drive_id = $4` / `fi.drive_id = $4`. Callers
    /// pre-resolve which drive they're operating in — native WebDAV
    /// derives it from the caller's default drive
    /// (`resolve_drive_id_for_native_webdav`); NC WebDAV takes it from
    /// the URL-selected chroot (`chroot.drive_id`). Shared by both
    /// surfaces so the single-query UNION ALL optimisation lands
    /// consistently and no path lookup keys on the doomed
    /// `storage.{files,folders}.user_id` column.
    pub async fn resolve_path_in_drive(
        &self,
        path: &str,
        drive_id: Uuid,
    ) -> Result<ResolvedResource, DomainError> {
        let Some((path, filename, folder_path)) = path_lookup_binds(path) else {
            return Err(DomainError::not_found("Resource", "empty path"));
        };

        // Widened SELECT: also fetches `blob_hash` (for file ETag) and
        // `tree_modified_at` (for folder ETag). Both share the same
        // canonical formulas as the rest of the codebase — see
        // [`File::compute_etag`] and [`Folder::compute_etag`]. Without
        // these two extra columns the resolver used to emit empty
        // ETag strings, and NC's `If-Match` round-trips broke
        // (see the F6b regression on `test_nc_put_mkcol_blake3.sh`).
        let row = sqlx::query_as::<
            _,
            (
                String,         // resource_type
                String,         // id
                String,         // name
                String,         // path
                Option<String>, // parent_id
                Uuid,           // drive_id
                i64,            // created_at
                i64,            // content_modified_at → entity `modified_at`
                Option<i64>,    // size
                Option<String>, // mime_type
                Option<String>, // folder_id
                Option<String>, // blob_hash (files only)
                Option<i64>,    // tree_modified_at (folders only)
            ),
        >(RESOLVE_PATH_SQL)
        .bind(path) // $1
        .bind(filename) // $2
        .bind(&folder_path) // $3
        .bind(drive_id) // $4
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| DomainError::internal_error("PathResolver", format!("resolve_in_drive: {e}")))?
        .ok_or_else(|| DomainError::not_found("Resource", path))?;

        let (
            resource_type,
            id,
            name,
            res_path,
            parent_id,
            drive_id,
            created_at,
            modified_at,
            size,
            mime_type,
            folder_id,
            blob_hash,
            tree_modified_at,
        ) = row;

        match resource_type.as_str() {
            "folder" => {
                let tree_mod = tree_modified_at.unwrap_or(modified_at) as u64;
                Ok(ResolvedResource::Folder(FolderDto {
                    etag: Folder::compute_etag(&id, tree_mod),
                    id,
                    name: name.clone(),
                    path: res_path,
                    parent_id,
                    drive_id,
                    created_at: epoch_to_datetime(created_at.max(0) as u64),
                    modified_at: epoch_to_datetime(modified_at.max(0) as u64),
                    tree_modified_at: epoch_to_datetime(tree_mod),
                    category: ResourceCategory::Folder,
                    // §14 provenance not selected by this resolver path —
                    // it's used for existence/type discrimination, not
                    // detailed DTO emission. Callers that need provenance
                    // reload through the repo.
                    created_by: None,
                    updated_by: None,
                    // Caller state flags not looked up here — the
                    // resolver is an internal utility that answers
                    // existence/type questions, not a wire emission
                    // path. Callers that emit to the SPA reload
                    // through the listing repo or the caller_flags
                    // helper.
                    is_favorite: false,
                    is_shared: false,
                }))
            }
            _ => {
                let mime = mime_type.unwrap_or_else(|| "application/octet-stream".to_string());
                let sz = size.unwrap_or(0) as u64;
                let hash = blob_hash.unwrap_or_default();
                let modified_at_u = modified_at as u64;
                let etag = File::compute_etag(&hash, modified_at_u);
                Ok(ResolvedResource::File(FileDto {
                    id,
                    name: name.clone(),
                    path: res_path,
                    size: sz,
                    mime_type: intern_mime(&mime),
                    folder_id,
                    created_at: epoch_to_datetime(created_at.max(0) as u64),
                    modified_at: epoch_to_datetime(modified_at_u),
                    category: category_for(&name, &mime),
                    content_hash: hash,
                    etag,
                    // §14 provenance not selected by this resolver path
                    created_by: None,
                    updated_by: None,
                    // Caller state flags not looked up here — see
                    // the folder branch above for rationale.
                    is_favorite: false,
                    is_shared: false,
                }))
            }
        }
    }

    /// Returns `true` if the resource at `path` belongs to `user_id`.
    /// Check whether `path` resolves to a folder or file within the
    /// given drive. Companion to `resolve_path_in_drive` — same scope
    /// filter, existence-only projection.
    pub async fn exists_in_drive(&self, path: &str, drive_id: Uuid) -> Result<bool, DomainError> {
        let Some((path, filename, folder_path)) = path_lookup_binds(path) else {
            return Ok(false);
        };

        let exists = sqlx::query_scalar::<_, bool>(PATH_EXISTS_SQL)
            .bind(path)
            .bind(filename)
            .bind(&folder_path)
            .bind(drive_id)
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| {
                DomainError::internal_error("PathResolver", format!("exists_in_drive: {e}"))
            })?;

        Ok(exists)
    }
}

#[cfg(test)]
mod path_lookup_binds_tests {
    use super::path_lookup_binds;

    #[test]
    fn splits_parent_path_and_name() {
        assert_eq!(
            path_lookup_binds("/Personal/docs/a.txt/"),
            Some(("Personal/docs/a.txt", "a.txt", "Personal/docs".to_string()))
        );
        assert_eq!(
            path_lookup_binds("top.txt"),
            Some(("top.txt", "top.txt", String::new()))
        );
        assert_eq!(path_lookup_binds("///"), None);
        assert_eq!(path_lookup_binds(""), None);
    }
}

#[cfg(feature = "integration_tests")]
// See the other `integration_tests` modules: with the feature on, the lib
// is also built as a plain dependency of `tests/`, where these helpers
// look unused.
#[allow(dead_code, unused_imports)]
mod resolver_plan_tests {
    //! Regression (Dec 2026 benchmark): the file half of the resolver was
    //! one `files LEFT JOIN folders` branch filtered by
    //! `(($3 = '' AND fi.folder_id IS NULL) OR fo.path = $3)`. Under a
    //! generic plan Postgres reached `storage.files` through the
    //! `idx_files_name_trgm` GIN index, so every WebDAV download cost
    //! 0.7-1.0 ms of database time that grew with the server's file count.
    //! In a large drive the folder lookups cost too: `path` and `drive_id`
    //! had one index each, so finding a folder read every drive's folder at
    //! that path, or every folder of the drive (0.2-0.8 ms with 20k
    //! folders). These pin the fixed form against a real database: the
    //! plan reaches a nested file through its parent folder, folders are
    //! indexed by drive AND path, and the rows returned are the ones the
    //! single-branch form returned.
    use super::*;
    use crate::integration_test_support::{ensure_clean_test_db, seeded_drive, test_db_url};
    use sqlx::postgres::PgPoolOptions;
    use sqlx::types::JsonValue;
    use sqlx::{Connection, PgConnection};

    /// Every plan node, depth first.
    fn plan_nodes<'a>(node: &'a JsonValue, out: &mut Vec<&'a JsonValue>) {
        out.push(node);
        if let Some(children) = node.get("Plans").and_then(JsonValue::as_array) {
            for child in children {
                plan_nodes(child, out);
            }
        }
    }

    fn field<'a>(node: &'a JsonValue, key: &str) -> &'a str {
        node.get(key).and_then(JsonValue::as_str).unwrap_or("")
    }

    /// The generic plan of `sql`, which binds `$1..$4` as
    /// [`path_candidates_sql`] does.
    ///
    /// `force_generic_plan` is the plan a prepared statement settles on
    /// after its fifth execution, which is the plan production runs.
    /// `enable_seqscan = off` because every table in the test database
    /// fits in a few pages, where a sequential scan is rightly cheapest and
    /// says nothing about 10k users; with it priced out, the plan shows
    /// which index each branch reaches its table through, and that is the
    /// property under test.
    async fn generic_plan(sql: &str) -> JsonValue {
        let mut conn = PgConnection::connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        sqlx::raw_sql(
            "SET plan_cache_mode = force_generic_plan;
             SET enable_seqscan = off;",
        )
        .execute(&mut conn)
        .await
        .expect("plan settings");
        sqlx::raw_sql(&format!(
            "PREPARE resolver_probe(text, text, text, uuid) AS {sql}"
        ))
        .execute(&mut conn)
        .await
        .expect("prepare");
        let plan: JsonValue = sqlx::query_scalar(
            "EXPLAIN (FORMAT JSON) EXECUTE resolver_probe(
                 'Personal/docs/a.txt', 'a.txt', 'Personal/docs',
                 '00000000-0000-4000-8000-0000000000aa')",
        )
        .fetch_one(&mut conn)
        .await
        .expect("explain");
        plan[0]["Plan"].clone()
    }

    async fn assert_reaches_files_through_parent_folder(sql: &str, which: &str) {
        let plan = generic_plan(sql).await;
        let mut nodes = Vec::new();
        plan_nodes(&plan, &mut nodes);

        let trgm: Vec<&str> = nodes
            .iter()
            .map(|n| field(n, "Index Name"))
            .filter(|name| *name == "idx_files_name_trgm")
            .collect();
        assert!(
            trgm.is_empty(),
            "{which}: the generic plan scans the trigram index, whose cost grows \
             with every file on the server: {plan:#}"
        );

        let through_folder = nodes.iter().any(|n| {
            field(n, "Relation Name") == "files" && field(n, "Index Cond").contains("folder_id")
        });
        assert!(
            through_folder,
            "{which}: the generic plan does not reach storage.files through the \
             parent folder's id: {plan:#}"
        );
    }

    #[tokio::test]
    async fn resolve_reaches_a_nested_file_through_its_parent_folder() {
        assert_reaches_files_through_parent_folder(RESOLVE_PATH_SQL, "resolve_path_in_drive").await;
    }

    #[tokio::test]
    async fn exists_reaches_a_nested_file_through_its_parent_folder() {
        assert_reaches_files_through_parent_folder(PATH_EXISTS_SQL, "exists_in_drive").await;
    }

    /// A folder is found by its path WITHIN a drive. With an index on
    /// `path` alone the lookup returns that path from every drive (every
    /// root is `Personal`); with one on `drive_id` alone it reads every
    /// folder of the drive. Pinned on the catalog, not on a plan: the
    /// test database holds a handful of folders, where Postgres rightly
    /// picks either single-column index and the plan says nothing about a
    /// 20k-folder drive. Fails when `idx_folders_drive_path` (migration
    /// 20261217180001) is dropped, made partial, or left INVALID by a
    /// failed concurrent build.
    #[tokio::test]
    async fn folders_are_indexed_by_drive_and_path() {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&test_db_url())
            .await
            .expect("connect to test DB — run tests/common/spawn-db.sh first");
        let indexed: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                   FROM pg_index i
                  WHERE i.indrelid = 'storage.folders'::regclass
                    AND i.indisvalid
                    AND i.indpred IS NULL
                    AND (SELECT array_agg(a.attname::text ORDER BY k.n)
                           FROM unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, n)
                           JOIN pg_attribute a
                             ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                          WHERE k.n <= 2) = ARRAY['drive_id', 'path'])",
        )
        .fetch_one(&pool)
        .await
        .expect("read the catalog");
        assert!(
            indexed,
            "storage.folders has no valid, complete index leading with (drive_id, path)"
        );
    }

    const PREFIX: &str = "rust-test-resolver-";

    /// One drive-root file and a small tree under the seeded drive:
    ///
    /// ```text
    /// <root>/<top>/            folder
    /// <root>/<top>/a.txt       file
    /// <root>/<top>/dup         folder AND file of the same name
    /// <root>/<top>/sub/        folder
    /// <root>/<top>/sub/a.txt   file
    /// <root>/<top>/sub/gone    file, trashed
    /// <root-file>              file with no folder, at the drive root
    /// ```
    struct Tree {
        pool: PgPool,
        drive: Uuid,
        top: Uuid,
        top_path: String,
        sub: Uuid,
        top_file: Uuid,
        sub_file: Uuid,
        dup_folder: Uuid,
        root_file: Uuid,
        root_file_name: String,
    }

    impl Tree {
        async fn seed() -> Tree {
            let pool = PgPoolOptions::new()
                .max_connections(2)
                .connect(&test_db_url())
                .await
                .expect("connect to test DB — run tests/common/spawn-db.sh first");
            ensure_clean_test_db(&pool).await;

            // Clear before seeding: a failed assertion skips the teardown,
            // and a leaked tree would collide on the unique name indexes.
            let like = format!("{PREFIX}%");
            for stmt in [
                "DELETE FROM storage.files WHERE name LIKE $1 AND folder_id IS NULL",
                "DELETE FROM storage.folders WHERE name LIKE $1",
            ] {
                sqlx::query(stmt)
                    .bind(&like)
                    .execute(&pool)
                    .await
                    .expect("clear leftovers");
            }

            let (user, drive, root) = seeded_drive(&pool).await;
            let tag = &Uuid::new_v4().to_string()[..8];
            let folder = |name: String, parent: Uuid| {
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, Uuid>(
                        "INSERT INTO storage.folders (name, parent_id, drive_id, created_by, updated_by)
                         VALUES ($1, $2, $3, $4, $4) RETURNING id",
                    )
                    .bind(name)
                    .bind(parent)
                    .bind(drive)
                    .bind(user)
                    .fetch_one(&pool)
                    .await
                    .expect("seed folder")
                }
            };
            let file = |name: String, parent: Option<Uuid>, trashed: bool| {
                let pool = pool.clone();
                async move {
                    // `storage.files.blob_hash` has no FK, so a fixture needs no blob.
                    sqlx::query_scalar::<_, Uuid>(
                        "INSERT INTO storage.files
                             (name, folder_id, drive_id, blob_hash, size, mime_type,
                              created_by, updated_by, content_modified_by, is_trashed)
                         VALUES ($1, $2, $3, repeat('d', 64), 1, 'text/plain', $4, $4, $4, $5)
                         RETURNING id",
                    )
                    .bind(name)
                    .bind(parent)
                    .bind(drive)
                    .bind(user)
                    .bind(trashed)
                    .fetch_one(&pool)
                    .await
                    .expect("seed file")
                }
            };

            let top = folder(format!("{PREFIX}{tag}"), root).await;
            let sub = folder("sub".into(), top).await;
            let dup_folder = folder("dup".into(), top).await;
            let top_file = file("a.txt".into(), Some(top), false).await;
            file("dup".into(), Some(top), false).await;
            let sub_file = file("a.txt".into(), Some(sub), false).await;
            file("gone".into(), Some(sub), true).await;
            let root_file_name = format!("{PREFIX}{tag}.txt");
            let root_file = file(root_file_name.clone(), None, false).await;

            let top_path: String =
                sqlx::query_scalar("SELECT path FROM storage.folders WHERE id = $1")
                    .bind(top)
                    .fetch_one(&pool)
                    .await
                    .expect("read path");

            Tree {
                pool,
                drive,
                top,
                top_path,
                sub,
                top_file,
                sub_file,
                dup_folder,
                root_file,
                root_file_name,
            }
        }

        fn resolver(&self) -> PathResolverService {
            PathResolverService::new(Arc::new(self.pool.clone()))
        }

        async fn teardown(self) {
            sqlx::query("DELETE FROM storage.files WHERE id = $1")
                .bind(self.root_file)
                .execute(&self.pool)
                .await
                .expect("cleanup root file");
            sqlx::query("DELETE FROM storage.folders WHERE id = $1")
                .bind(self.top)
                .execute(&self.pool)
                .await
                .expect("cleanup tree");
        }
    }

    /// `(kind, id, path)` of a resolved resource.
    type Resolved = (&'static str, Uuid, String);

    /// What `path` resolves to, or `None`.
    async fn resolved(t: &Tree, path: &str, drive: Uuid) -> Option<Resolved> {
        match t.resolver().resolve_path_in_drive(path, drive).await {
            Ok(ResolvedResource::Folder(f)) => Some(("folder", f.id.parse().unwrap(), f.path)),
            Ok(ResolvedResource::File(f)) => Some(("file", f.id.parse().unwrap(), f.path)),
            Err(e) if matches!(e.kind, crate::common::errors::ErrorKind::NotFound) => None,
            Err(e) => panic!("resolve {path}: {e}"),
        }
    }

    #[tokio::test]
    async fn resolves_folders_nested_files_and_drive_root_files() {
        let t = Tree::seed().await;
        let top = t.top_path.clone();
        let other_drive = Uuid::new_v4();

        let cases: Vec<(String, Uuid, Option<Resolved>)> = vec![
            (top.clone(), t.drive, Some(("folder", t.top, top.clone()))),
            (
                format!("{top}/sub"),
                t.drive,
                Some(("folder", t.sub, format!("{top}/sub"))),
            ),
            (
                format!("{top}/a.txt"),
                t.drive,
                Some(("file", t.top_file, format!("{top}/a.txt"))),
            ),
            (
                format!("/{top}/sub/a.txt/"),
                t.drive,
                Some(("file", t.sub_file, format!("{top}/sub/a.txt"))),
            ),
            // A folder and a file of the same name: the folder wins.
            (
                format!("{top}/dup"),
                t.drive,
                Some(("folder", t.dup_folder, format!("{top}/dup"))),
            ),
            (format!("{top}/sub/gone"), t.drive, None),
            (format!("{top}/sub/missing"), t.drive, None),
            (
                t.root_file_name.clone(),
                t.drive,
                Some(("file", t.root_file, t.root_file_name.clone())),
            ),
            // The same paths in a drive that holds none of them.
            (format!("{top}/sub/a.txt"), other_drive, None),
            (t.root_file_name.clone(), other_drive, None),
            ("/".into(), t.drive, None),
        ];

        let mut failures = Vec::new();
        for (path, drive, want) in &cases {
            let got = resolved(&t, path, *drive).await;
            if got != *want {
                failures.push(format!("{path}: got {got:?}, want {want:?}"));
            }
            let exists = t
                .resolver()
                .exists_in_drive(path, *drive)
                .await
                .expect("exists_in_drive");
            if exists != want.is_some() {
                failures.push(format!("{path}: exists_in_drive = {exists}"));
            }
        }

        t.teardown().await;
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
