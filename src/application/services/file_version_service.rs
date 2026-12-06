//! File version history: list, download, restore and delete, authorized.
//!
//! The grant is the FILE's: whoever may read a file may read its history,
//! and whoever may update it may restore or delete a version. A version id
//! is only ever looked up together with its file id, so authorizing the
//! file authorizes the version — a version id from another file (or, in
//! multi-tenant mode, another tenant, which row-level security already
//! hides) answers 404 exactly like a missing one.
//!
//! Restore does not write bytes. It takes a reference on the version's
//! content and hands it to the ordinary content-update path
//! (`FileUploadService::update_file_content_by_id_with_perms`), so a
//! restore is a normal save: the current content becomes a version, quota
//! is checked on growth, caches are invalidated, sync clients see a new
//! etag, and the file keeps its id — and therefore every grant and share
//! on it. See `docs/architecture/file-versions.md`.

use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures::Stream;
use uuid::Uuid;

use crate::application::dtos::file_dto::FileDto;
use crate::application::dtos::file_version_dto::FileVersionDto;
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::file_ports::StoredBlob;
use crate::application::ports::file_version_ports::{FileVersion, FileVersionRepository};
use crate::application::ports::storage_ports::FileReadPort;
use crate::application::services::file_upload_service::FileUploadService;
use crate::common::errors::DomainError;
use crate::domain::services::authorization::{Permission, Resource, Subject};
use crate::infrastructure::repositories::pg::FileBlobReadRepository;
use crate::infrastructure::services::blob_handler::BlobHandler;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>;

/// A version's bytes, ready to stream.
pub struct VersionContent {
    pub version: FileVersion,
    /// The file's current name, for `Content-Disposition`.
    pub file_name: String,
    pub stream: ByteStream,
}

pub struct FileVersionService {
    versions: Arc<dyn FileVersionRepository>,
    authz: Arc<PgAclEngine>,
    blobs: Arc<BlobHandler>,
    file_read: Arc<FileBlobReadRepository>,
    uploads: Arc<FileUploadService>,
}

fn parse_id(kind: &'static str, raw: &str) -> Result<Uuid, DomainError> {
    Uuid::parse_str(raw).map_err(|_| DomainError::not_found(kind, raw.to_string()))
}

impl FileVersionService {
    pub fn new(
        versions: Arc<dyn FileVersionRepository>,
        authz: Arc<PgAclEngine>,
        blobs: Arc<BlobHandler>,
        file_read: Arc<FileBlobReadRepository>,
        uploads: Arc<FileUploadService>,
    ) -> Self {
        Self {
            versions,
            authz,
            blobs,
            file_read,
            uploads,
        }
    }

    async fn require(
        &self,
        caller_id: Uuid,
        perm: Permission,
        file_id: &str,
    ) -> Result<Uuid, DomainError> {
        let file = parse_id("File", file_id)?;
        self.authz
            .require(Subject::User(caller_id), perm, Resource::File(file))
            .await?;
        Ok(file)
    }

    async fn version(&self, file: Uuid, version_id: &str) -> Result<FileVersion, DomainError> {
        let version = parse_id("FileVersion", version_id)?;
        self.versions
            .get(file, version)
            .await?
            .ok_or_else(|| DomainError::not_found("FileVersion", version_id.to_string()))
    }

    /// Every version of the file, newest first. Needs `Read` on the file.
    pub async fn list_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
    ) -> Result<Vec<FileVersionDto>, DomainError> {
        let file = self.require(caller_id, Permission::Read, file_id).await?;
        Ok(self
            .versions
            .list(file)
            .await?
            .into_iter()
            .map(FileVersionDto::from)
            .collect())
    }

    /// One version's exact bytes. Needs `Read` on the file.
    pub async fn content_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        version_id: &str,
    ) -> Result<VersionContent, DomainError> {
        let file = self.require(caller_id, Permission::Read, file_id).await?;
        let version = self.version(file, version_id).await?;
        let file_name = self
            .file_read
            .get_file_or_trashed(file_id)
            .await?
            .name()
            .to_string();
        let stream = self.blobs.read_blob_stream(&version.blob_hash).await?;
        Ok(VersionContent {
            version,
            file_name,
            stream,
        })
    }

    /// Make a version the file's current content. Needs `Update` on the
    /// file; the content-update path checks it again along with quota.
    pub async fn restore_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        version_id: &str,
    ) -> Result<FileDto, DomainError> {
        let file = self.require(caller_id, Permission::Update, file_id).await?;
        let version = self.version(file, version_id).await?;
        // The update path consumes exactly one reference on the content it
        // installs (and releases it on any refusal), as it would for a
        // freshly uploaded blob. Take that reference here; the version
        // keeps its own.
        self.blobs.add_reference(&version.blob_hash).await?;
        let dto = self
            .uploads
            .update_file_content_by_id_with_perms(
                caller_id,
                file_id,
                StoredBlob {
                    hash: version.blob_hash.clone(),
                    size: version.size,
                    is_new_blob: false,
                },
                // A restore is a new change: the content clock is now, so
                // sync clients that compare mtimes see it.
                None,
                None,
            )
            .await?;
        tracing::info!(
            target: "audit",
            event = "file_versions.restored",
            caller_id = %caller_id,
            file_id = %file,
            version_id = %version.id,
            "🗂️ file version restored",
        );
        Ok(dto)
    }

    /// Delete one version. Needs `Update` on the file.
    pub async fn delete_with_perms(
        &self,
        caller_id: Uuid,
        file_id: &str,
        version_id: &str,
    ) -> Result<(), DomainError> {
        let file = self.require(caller_id, Permission::Update, file_id).await?;
        let version = parse_id("FileVersion", version_id)?;
        if !self.versions.delete(file, version).await? {
            return Err(DomainError::not_found(
                "FileVersion",
                version_id.to_string(),
            ));
        }
        tracing::info!(
            target: "audit",
            event = "file_versions.deleted",
            caller_id = %caller_id,
            file_id = %file,
            version_id = %version,
            "🗂️ file version deleted",
        );
        Ok(())
    }
}
