//! Where the bytes of an unfinished resumable upload live.
//!
//! The same layout the chunked-upload service uses: one directory per
//! upload, one file per part, assembled in order by
//! `upload_ingest::stream_from_files`. Two differences, both required by
//! tus:
//!
//! - **Parts have no fixed size or index.** Each accepted PATCH body is
//!   one part of whatever length arrived. Its name is random, and the
//!   order and expected sizes are in the upload's database row, so a file
//!   here that the row does not list is not part of the upload.
//! - **A part is fsynced before the row may mention it**
//!   ([`ResumablePartStore::seal`]). The offset a client is told therefore
//!   never counts bytes a power cut could take back.
//!
//! **Tenant namespace.** The default tenant's uploads sit under the
//! chunk root (`OXICLOUD_CHUNK_DIR`, else `<storage>/.uploads`) in
//! `tus/`. Any other tenant's sit inside that tenant's storage root,
//! `<storage>/.tenants/<tenant-id>/.uploads/tus/`, beside its `.blobs/`.
//! With no tenant in scope there is no directory at all: the call fails,
//! like a blob access without a tenant.
//!
//! These files are scratch (`src/AGENTS.md` § Storage backend access):
//! losing the local disk loses unfinished uploads, which their clients
//! restart, and nothing a user already stored.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tokio::fs;
use uuid::Uuid;

use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::DEFAULT_TENANT_ID;
use crate::infrastructure::services::tenant_routed_blob_backend::TENANTS_DIR;

/// Directory under an uploads root that holds resumable uploads.
const TUS_DIR: &str = "tus";
/// A tenant's own uploads root, inside its storage root.
const TENANT_UPLOADS_DIR: &str = ".uploads";

pub struct ResumablePartStore {
    /// `<chunk root>/tus`: the default tenant's uploads.
    default_root: PathBuf,
    /// `<storage>/.tenants`.
    tenants_root: PathBuf,
}

impl ResumablePartStore {
    pub fn new(chunk_root: &Path, storage_path: &Path) -> Self {
        Self {
            default_root: chunk_root.join(TUS_DIR),
            tenants_root: storage_path.join(TENANTS_DIR),
        }
    }

    fn io(what: &str, e: std::io::Error) -> DomainError {
        DomainError::internal_error("ResumableUpload", format!("{what}: {e}"))
    }

    /// The uploads directory of the tenant this task runs for.
    pub fn root(&self) -> Result<PathBuf, DomainError> {
        let Some(tenant) = tenant_context::current() else {
            tracing::warn!(
                target: "audit",
                event = "tenancy.upload_storage_without_tenant",
                reason = "no_tenant_in_scope",
                "👮🏻‍♂️ resumable-upload storage requested outside any tenant scope",
            );
            return Err(DomainError::internal_error(
                "ResumableUpload",
                "no tenant in scope",
            ));
        };
        Ok(if tenant == DEFAULT_TENANT_ID {
            self.default_root.clone()
        } else {
            self.tenants_root
                .join(tenant.to_string())
                .join(TENANT_UPLOADS_DIR)
                .join(TUS_DIR)
        })
    }

    pub fn upload_dir(&self, upload_id: Uuid) -> Result<PathBuf, DomainError> {
        Ok(self.root()?.join(upload_id.to_string()))
    }

    /// A fresh part file path for `upload_id` (the directory is created;
    /// the file is not).
    pub async fn new_part(&self, upload_id: Uuid) -> Result<(String, PathBuf), DomainError> {
        let dir = self.upload_dir(upload_id)?;
        fs::create_dir_all(&dir)
            .await
            .map_err(|e| Self::io("create upload directory", e))?;
        let name = format!("part-{}", Uuid::new_v4().simple());
        let path = dir.join(&name);
        Ok((name, path))
    }

    /// Make a written part durable: the file's data, then the directory
    /// entry that names it. Only after this may the database row count
    /// its bytes.
    pub async fn seal(&self, path: &Path) -> Result<(), DomainError> {
        let file = fs::File::open(path)
            .await
            .map_err(|e| Self::io("open part for sync", e))?;
        file.sync_all()
            .await
            .map_err(|e| Self::io("sync part", e))?;
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            let dir = fs::File::open(dir)
                .await
                .map_err(|e| Self::io("open upload directory for sync", e))?;
            dir.sync_all()
                .await
                .map_err(|e| Self::io("sync upload directory", e))?;
        }
        Ok(())
    }

    /// Remove a part the row never came to mention.
    pub async fn discard_part(&self, path: &Path) {
        if let Err(e) = fs::remove_file(path).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), "could not remove an unrecorded upload part: {e}");
        }
    }

    /// The part files of an upload in assembly order, each checked to be
    /// exactly as long as the row says.
    ///
    /// A missing or differently sized part is refused here: assembling it
    /// would store a file that is not what the client sent.
    pub async fn verified_parts(
        &self,
        upload_id: Uuid,
        names: &[String],
        sizes: &[u64],
    ) -> Result<Vec<PathBuf>, DomainError> {
        let dir = self.upload_dir(upload_id)?;
        let mut paths = Vec::with_capacity(names.len());
        for (name, expected) in names.iter().zip(sizes) {
            let path = dir.join(name);
            let actual = match fs::metadata(&path).await {
                Ok(m) => Some(m.len()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(Self::io("stat part", e)),
            };
            if actual != Some(*expected) {
                tracing::error!(
                    target: "audit",
                    event = "tus.part_integrity_failed",
                    reason = if actual.is_none() { "part_missing" } else { "part_size_mismatch" },
                    upload_id = %upload_id,
                    part = %name,
                    expected = *expected,
                    actual = ?actual,
                    "👮🏻‍♂️ a recorded upload part is not what was stored; the upload will not be assembled",
                );
                return Err(DomainError::internal_error(
                    "ResumableUpload",
                    "a stored part of this upload is missing or damaged",
                ));
            }
            paths.push(path);
        }
        Ok(paths)
    }

    /// Remove an upload's directory and everything in it. Absent counts
    /// as removed.
    pub async fn remove_upload(&self, upload_id: Uuid) -> std::io::Result<()> {
        let dir = self
            .upload_dir(upload_id)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        match fs::remove_dir_all(&dir).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Every upload directory of the current tenant with its last
    /// modification time, for the orphan sweep. Entries whose name is not
    /// an upload id are not ours and are never listed.
    pub async fn upload_dirs(&self) -> Result<Vec<(Uuid, Option<SystemTime>)>, DomainError> {
        let root = self.root()?;
        let mut entries = match fs::read_dir(&root).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Self::io("list uploads directory", e)),
        };
        let mut out = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Self::io("list uploads directory", e))?
        {
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| Uuid::parse_str(n).ok())
            else {
                continue;
            };
            let mtime = entry.metadata().await.ok().and_then(|m| m.modified().ok());
            out.push((id, mtime));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::tenant::TenantId;

    fn store(tmp: &Path) -> ResumablePartStore {
        ResumablePartStore::new(&tmp.join(".uploads"), tmp)
    }

    #[tokio::test]
    async fn each_tenant_gets_its_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let other = TenantId(Uuid::new_v4());
        let id = Uuid::new_v4();

        let default_dir = tenant_context::scope(DEFAULT_TENANT_ID, async { s.upload_dir(id) })
            .await
            .unwrap();
        let other_dir = tenant_context::scope(other, async { s.upload_dir(id) })
            .await
            .unwrap();

        assert_eq!(
            default_dir,
            tmp.path().join(".uploads").join("tus").join(id.to_string())
        );
        assert_eq!(
            other_dir,
            tmp.path()
                .join(".tenants")
                .join(other.to_string())
                .join(".uploads")
                .join("tus")
                .join(id.to_string())
        );
    }

    #[tokio::test]
    async fn a_part_that_is_not_what_the_row_says_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let id = Uuid::new_v4();
        tenant_context::scope(DEFAULT_TENANT_ID, async {
            let (name, path) = s.new_part(id).await.unwrap();
            fs::write(&path, b"12345").await.unwrap();
            s.seal(&path).await.unwrap();

            let ok = s
                .verified_parts(id, std::slice::from_ref(&name), &[5])
                .await
                .unwrap();
            assert_eq!(ok, vec![path.clone()]);

            // Truncated on disk: never assembled.
            assert!(
                s.verified_parts(id, std::slice::from_ref(&name), &[6])
                    .await
                    .is_err()
            );
            // Missing: a read failure is not "empty part".
            assert!(
                s.verified_parts(id, &["part-missing".to_string()], &[0])
                    .await
                    .is_err()
            );

            s.remove_upload(id).await.unwrap();
            // Absent counts as removed.
            s.remove_upload(id).await.unwrap();
            assert!(!path.exists());
        })
        .await;
    }

    #[tokio::test]
    async fn only_upload_ids_are_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        let id = Uuid::new_v4();
        tenant_context::scope(DEFAULT_TENANT_ID, async {
            s.new_part(id).await.unwrap();
            fs::create_dir_all(s.root().unwrap().join("not-an-upload"))
                .await
                .unwrap();
            let listed: Vec<Uuid> = s
                .upload_dirs()
                .await
                .unwrap()
                .into_iter()
                .map(|d| d.0)
                .collect();
            assert_eq!(listed, vec![id]);
        })
        .await;
    }
}
