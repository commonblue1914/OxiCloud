//! Where one upload protocol keeps its unfinished uploads, per tenant.
//!
//! The default tenant's sit under the chunk root (`OXICLOUD_CHUNK_DIR`,
//! else `<storage>/.uploads`), where they always were. Any other tenant's
//! sit inside that tenant's storage root,
//! `<storage>/.tenants/<tenant-id>/.uploads/<protocol>/`, beside its
//! `.blobs/`. With no tenant in scope there is no directory at all: the
//! call fails, like a blob access without a tenant.
//!
//! Shared by the tus doors (`tus`) and the NextCloud chunked protocol
//! (`nextcloud`), whose sessions are named by the client and filed under a
//! username: without the tenant in the path, `alice` of one tenant would
//! read and assemble the chunks of `alice` of another.

use std::path::{Path, PathBuf};

use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::DEFAULT_TENANT_ID;
use crate::infrastructure::services::tenant_routed_blob_backend::TENANTS_DIR;

/// A tenant's own uploads root, inside its storage root.
const TENANT_UPLOADS_DIR: &str = ".uploads";

#[derive(Debug, Clone)]
pub struct TenantUploadRoot {
    /// `<chunk root>/<protocol>`: the default tenant's uploads.
    default_root: PathBuf,
    /// `<storage>/.tenants`.
    tenants_root: PathBuf,
    /// Directory under an uploads root that holds this protocol's uploads.
    protocol_dir: &'static str,
}

impl TenantUploadRoot {
    pub fn new(chunk_root: &Path, storage_path: &Path, protocol_dir: &'static str) -> Self {
        Self {
            default_root: chunk_root.join(protocol_dir),
            tenants_root: storage_path.join(TENANTS_DIR),
            protocol_dir,
        }
    }

    /// The uploads directory of the tenant this task runs for.
    pub fn resolve(&self) -> Result<PathBuf, DomainError> {
        let Some(tenant) = tenant_context::current() else {
            tracing::warn!(
                target: "audit",
                event = "tenancy.upload_storage_without_tenant",
                reason = "no_tenant_in_scope",
                protocol = self.protocol_dir,
                "👮🏻‍♂️ unfinished-upload storage requested outside any tenant scope",
            );
            return Err(DomainError::internal_error(
                "UploadStorage",
                "no tenant in scope",
            ));
        };
        Ok(if tenant == DEFAULT_TENANT_ID {
            self.default_root.clone()
        } else {
            self.tenants_root
                .join(tenant.to_string())
                .join(TENANT_UPLOADS_DIR)
                .join(self.protocol_dir)
        })
    }
}
