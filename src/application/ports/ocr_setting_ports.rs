//! Port for a tenant's OCR switch: whether its files may be sent to the
//! server's OCR extractor (an Apache Tika server).
//!
//! The switch is the tenant's own setting, stored in
//! `storage.tenant_ocr_settings` (tenant-scoped, row-level security), so
//! every method acts on the tenant the CALLING TASK runs for. Who may change
//! it is decided by `OcrSettingService`, never by an implementation of this
//! port.
//!
//! Design: `docs/architecture/content-extraction.md`.

use async_trait::async_trait;
use uuid::Uuid;

use crate::common::errors::DomainError;

/// The switch of a tenant that never set one.
///
/// THE default, in one place. A single-tenant install follows the server
/// setting alone, as OpenCloud's `SEARCH_EXTRACTOR_TYPE=tika` does: on.
/// In multi-tenant mode a tenant's files go to Tika only once one of its
/// administrators turns OCR on (off by default: sending a tenant's files
/// to another service is the tenant's decision, not the platform's).
pub fn ocr_default_for_mode(multi_tenant: bool) -> bool {
    !multi_tenant
}

#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait OcrSettingPort: Send + Sync + 'static {
    /// The current tenant's stored switch; `None` if it never set one.
    async fn get(&self) -> Result<Option<bool>, DomainError>;

    /// Store the current tenant's switch. Turning it off also marks the
    /// tenant's existing files as due for OCR again, should it be turned
    /// back on.
    async fn set(&self, enabled: bool, updated_by: Uuid) -> Result<(), DomainError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new tenant on a multi-tenant server sends nothing to Tika until
    /// its administrator turns OCR on; a single-tenant install follows
    /// the server setting.
    #[test]
    fn ocr_is_off_for_a_new_tenant_and_on_for_a_single_tenant_install() {
        assert!(!ocr_default_for_mode(true));
        assert!(ocr_default_for_mode(false));
    }
}
