//! `TenantRoutedBlobBackend` — one blob namespace per tenant.
//!
//! Installed only in multi-tenant mode, as the outermost blob backend
//! wrapper. Each call is routed by the tenant of the calling task
//! (`common::tenant_context`):
//!
//! * the **default tenant** goes to the backend the server was configured
//!   with, unchanged — existing blobs stay exactly where they are (the
//!   2026-12-06 upgrade decision: no byte copy);
//! * **every other tenant** gets its own local backend rooted at
//!   `<storage_path>/.tenants/<tenant-id>/`, created on first use;
//! * a task with **no tenant** gets an error, never a namespace: it fails
//!   closed exactly as its database connection does.
//!
//! Why a namespace and not just a database row: blobs are
//! content-addressed, so tenant A and tenant B uploading the same bytes
//! compute the same hash. In one shared namespace that is one file, and A's
//! garbage collection deleting "its" blob would delete B's bytes. Here the
//! two are different files, so a tenant's cleanup can only ever touch its
//! own namespace.
//!
//! Multi-tenant mode is local-storage only in M1; `di.rs` refuses to boot
//! it on S3/Azure or with blob encryption rather than route tenants to an
//! unencrypted namespace beside an encrypted default.
//!
//! See `docs/architecture/multi-tenancy.md`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;

use crate::application::ports::blob_storage_ports::{
    BlobListPage, BlobStorageBackend, BlobStream, BoxFut, StorageHealthStatus,
};
use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::TenantId;
use crate::infrastructure::services::local_blob_backend::LocalBlobBackend;

pub struct TenantRoutedBlobBackend {
    default: Arc<dyn BlobStorageBackend>,
    tenants_root: PathBuf,
    tenants: DashMap<TenantId, Arc<LocalBlobBackend>>,
}

/// Directory under the storage path that holds one namespace per
/// non-default tenant.
pub const TENANTS_DIR: &str = ".tenants";

impl TenantRoutedBlobBackend {
    pub fn new(default: Arc<dyn BlobStorageBackend>, storage_path: &Path) -> Self {
        Self {
            default,
            tenants_root: storage_path.join(TENANTS_DIR),
            tenants: DashMap::new(),
        }
    }

    /// The namespace root of `tenant` (non-default tenants only).
    pub fn tenant_root(&self, tenant: TenantId) -> PathBuf {
        self.tenants_root.join(tenant.to_string())
    }

    fn no_tenant() -> DomainError {
        tracing::error!(
            target: "audit",
            event = "tenancy.blob_access_without_tenant",
            reason = "no_tenant_in_scope",
            "blob access outside a tenant scope refused",
        );
        DomainError::internal_error(
            "BlobStorage",
            "blob access outside a tenant scope (multi-tenant mode)",
        )
    }

    /// The backend for the calling task's tenant. `Ok((backend, needs_init))`.
    ///
    /// Call it INSIDE the returned future, never when the method is called:
    /// a future may be created before the scope it is polled in.
    fn route(&self) -> Result<(Arc<dyn BlobStorageBackend>, bool), DomainError> {
        let tenant = tenant_context::current().ok_or_else(Self::no_tenant)?;
        if tenant.is_default() {
            return Ok((self.default.clone(), false));
        }
        if let Some(b) = self.tenants.get(&tenant) {
            return Ok((b.clone() as Arc<dyn BlobStorageBackend>, false));
        }
        let backend = self
            .tenants
            .entry(tenant)
            .or_insert_with(|| Arc::new(LocalBlobBackend::new(&self.tenant_root(tenant))))
            .clone();
        // `initialize` creates the directories; idempotent, so a race
        // between two first calls just runs it twice.
        Ok((backend as Arc<dyn BlobStorageBackend>, true))
    }

    async fn ready(&self) -> Result<Arc<dyn BlobStorageBackend>, DomainError> {
        let (b, init) = self.route()?;
        if init {
            b.initialize().await?;
        }
        Ok(b)
    }
}

impl BlobStorageBackend for TenantRoutedBlobBackend {
    fn initialize(&self) -> BoxFut<'_, Result<(), DomainError>> {
        // Boot initialises the default backend; tenant namespaces are
        // initialised lazily on first use.
        let inner = self.default.clone();
        Box::pin(async move { inner.initialize().await })
    }

    fn put_blob(&self, hash: &str, source_path: &Path) -> BoxFut<'_, Result<u64, DomainError>> {
        let hash = hash.to_owned();
        let source_path = source_path.to_owned();
        Box::pin(async move {
            let routed = self.route();
            let (b, init) = routed?;
            if init {
                b.initialize().await?;
            }
            b.put_blob(&hash, &source_path).await
        })
    }

    fn put_blob_from_bytes(&self, hash: &str, data: Bytes) -> BoxFut<'_, Result<u64, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            let (b, init) = routed?;
            if init {
                b.initialize().await?;
            }
            b.put_blob_from_bytes(&hash, data).await
        })
    }

    fn put_blob_from_bytes_unsynced(
        &self,
        hash: &str,
        data: Bytes,
    ) -> BoxFut<'_, Result<u64, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            let (b, init) = routed?;
            if init {
                b.initialize().await?;
            }
            b.put_blob_from_bytes_unsynced(&hash, data).await
        })
    }

    fn put_blob_from_bytes_replace(
        &self,
        hash: &str,
        data: Bytes,
    ) -> BoxFut<'_, Result<u64, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            let (b, init) = routed?;
            if init {
                b.initialize().await?;
            }
            b.put_blob_from_bytes_replace(&hash, data).await
        })
    }

    fn sync_blobs(&self, hashes: &[String]) -> BoxFut<'_, Result<(), DomainError>> {
        let hashes = hashes.to_vec();
        Box::pin(async move {
            let routed = self.route();
            routed?.0.sync_blobs(&hashes).await
        })
    }

    fn get_blob_stream(&self, hash: &str) -> BoxFut<'_, Result<BlobStream, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            routed?.0.get_blob_stream(&hash).await
        })
    }

    fn get_blob_range_stream(
        &self,
        hash: &str,
        start: u64,
        end: Option<u64>,
    ) -> BoxFut<'_, Result<BlobStream, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            routed?.0.get_blob_range_stream(&hash, start, end).await
        })
    }

    fn delete_blob(&self, hash: &str) -> BoxFut<'_, Result<(), DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            routed?.0.delete_blob(&hash).await
        })
    }

    fn blob_exists(&self, hash: &str) -> BoxFut<'_, Result<bool, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            routed?.0.blob_exists(&hash).await
        })
    }

    fn blob_size(&self, hash: &str) -> BoxFut<'_, Result<u64, DomainError>> {
        let hash = hash.to_owned();
        Box::pin(async move {
            let routed = self.route();
            routed?.0.blob_size(&hash).await
        })
    }

    fn health_check(&self) -> BoxFut<'_, Result<StorageHealthStatus, DomainError>> {
        // The platform's storage health is the configured backend's.
        let inner = self.default.clone();
        Box::pin(async move { inner.health_check().await })
    }

    fn backend_type(&self) -> &'static str {
        self.default.backend_type()
    }

    fn local_blob_path(&self, hash: &str) -> Option<PathBuf> {
        // No tenant → no path: a caller that falls back to streaming then
        // gets the routed error instead of another tenant's file.
        self.route().ok()?.0.local_blob_path(hash)
    }

    fn uncached(&self) -> Option<Arc<dyn BlobStorageBackend>> {
        let (b, _) = self.route().ok()?;
        // Local namespaces have no cache layer; the default may.
        b.uncached().or(Some(b))
    }

    fn read_prefetch(&self) -> usize {
        self.default.read_prefetch()
    }

    fn list_blob_hashes(
        &self,
        cursor: Option<String>,
        limit: usize,
    ) -> BoxFut<'_, Result<BlobListPage, DomainError>> {
        Box::pin(async move { self.ready().await?.list_blob_hashes(cursor, limit).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use uuid::Uuid;

    fn hash_of(data: &[u8]) -> String {
        blake3::hash(data).to_hex().to_string()
    }

    /// The same content stored by two tenants is two files, and deleting it
    /// for one leaves the other's bytes intact — the shared-namespace bug
    /// this wrapper exists to prevent.
    ///
    /// Also pins LAZY routing: each call below builds its future OUTSIDE
    /// the tenant scope and polls it inside. Routing at call time (the
    /// first version did) sent every one of them to the default namespace
    /// here, and would do the same for any caller that creates a future
    /// before entering `tenant_context::scope`.
    #[tokio::test]
    async fn same_content_in_two_tenants_is_two_blobs() {
        let dir = TempDir::new().unwrap();
        let default: Arc<dyn BlobStorageBackend> = Arc::new(LocalBlobBackend::new(dir.path()));
        default.initialize().await.unwrap();
        let routed = TenantRoutedBlobBackend::new(default, dir.path());
        let a = TenantId(Uuid::new_v4());
        let b = TenantId(Uuid::new_v4());
        let data = Bytes::from_static(b"identical bytes in two tenants");
        let h = hash_of(&data);

        for t in [a, b] {
            tenant_context::scope(t, routed.put_blob_from_bytes(&h, data.clone()))
                .await
                .unwrap();
        }
        tenant_context::scope(a, routed.delete_blob(&h))
            .await
            .unwrap();

        assert!(
            !tenant_context::scope(a, routed.blob_exists(&h))
                .await
                .unwrap()
        );
        assert!(
            tenant_context::scope(b, routed.blob_exists(&h))
                .await
                .unwrap()
        );
        // The default namespace never saw it.
        assert!(
            !tenant_context::scope(
                crate::domain::entities::tenant::DEFAULT_TENANT_ID,
                routed.blob_exists(&h)
            )
            .await
            .unwrap()
        );
        assert!(routed.tenant_root(b).join(".blobs").exists());
    }
}
