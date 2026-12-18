//! PostgreSQL side of a tenant's OCR switch (`storage.tenant_ocr_settings`,
//! migration `20261217010000_ocr_setting_and_index_retry.sql`).
//!
//! The table is tenant-scoped: the row read or written is the calling
//! task's tenant's, chosen by row-level security and the `tenant_id`
//! column default. Neither statement names a tenant.

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use crate::application::ports::ocr_setting_ports::OcrSettingPort;
use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::pg_error;

pub struct OcrSettingPgRepository {
    pool: Arc<PgPool>,
}

impl OcrSettingPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn map_err(what: &str, e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend(
                "OcrSetting",
                format!("Database unavailable: {e}"),
            );
        }
        DomainError::database_error(format!("OCR setting {what}: {e}"))
    }
}

#[async_trait]
impl OcrSettingPort for OcrSettingPgRepository {
    async fn get(&self) -> Result<Option<bool>, DomainError> {
        let row: Option<(Option<bool>,)> = sqlx::query_as(
            "SELECT enabled FROM storage.tenant_ocr_settings
              WHERE tenant_id = auth.current_tenant_id()",
        )
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("read", e))?;
        Ok(row.and_then(|(enabled,)| enabled))
    }

    async fn set(&self, enabled: bool, updated_by: Uuid) -> Result<(), DomainError> {
        // Off clears the backfill mark, so that turning OCR on again
        // re-queues the files that arrived while it was off.
        sqlx::query(
            "INSERT INTO storage.tenant_ocr_settings (enabled, updated_by)
             VALUES ($1, $2)
             ON CONFLICT (tenant_id) DO UPDATE SET
                    enabled            = EXCLUDED.enabled,
                    backfill_queued_at = CASE WHEN EXCLUDED.enabled
                                              THEN storage.tenant_ocr_settings.backfill_queued_at
                                              END,
                    updated_by         = EXCLUDED.updated_by,
                    updated_at         = now()",
        )
        .bind(enabled)
        .bind(updated_by)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("write", e))?;
        Ok(())
    }
}
