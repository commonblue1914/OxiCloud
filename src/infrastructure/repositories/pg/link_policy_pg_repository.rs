//! PostgreSQL side of a tenant's public-link policy
//! (`storage.tenant_link_policies`, migration
//! `20261209000000_link_controls_and_drops.sql`).
//!
//! The table is tenant-scoped: the row read or written is the calling
//! task's tenant's, chosen by row-level security and the `tenant_id`
//! column default. Neither statement names a tenant.

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::PgPool;
use uuid::Uuid;

use crate::application::ports::link_policy_ports::{LinkPolicy, LinkPolicyPort};
use crate::common::errors::DomainError;
use crate::infrastructure::repositories::pg::pg_error;

pub struct LinkPolicyPgRepository {
    pool: Arc<PgPool>,
}

impl LinkPolicyPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn map_err(what: &str, e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend(
                "LinkPolicy",
                format!("Database unavailable: {e}"),
            );
        }
        DomainError::database_error(format!("link policy {what}: {e}"))
    }
}

#[async_trait]
impl LinkPolicyPort for LinkPolicyPgRepository {
    async fn get(&self) -> Result<Option<LinkPolicy>, DomainError> {
        let row: Option<(bool, bool, bool, Option<i32>)> = sqlx::query_as(
            "SELECT links_enabled, drops_enabled, require_password, max_expiry_days
               FROM storage.tenant_link_policies
              WHERE tenant_id = auth.current_tenant_id()",
        )
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("read", e))?;
        Ok(row.map(
            |(links_enabled, drops_enabled, require_password, days)| LinkPolicy {
                links_enabled,
                drops_enabled,
                require_password,
                max_expiry_days: days.and_then(|d| u32::try_from(d).ok()),
            },
        ))
    }

    async fn set(&self, policy: LinkPolicy, updated_by: Uuid) -> Result<(), DomainError> {
        sqlx::query(
            "INSERT INTO storage.tenant_link_policies
                    (links_enabled, drops_enabled, require_password, max_expiry_days, updated_by)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tenant_id) DO UPDATE SET
                    links_enabled    = EXCLUDED.links_enabled,
                    drops_enabled    = EXCLUDED.drops_enabled,
                    require_password = EXCLUDED.require_password,
                    max_expiry_days  = EXCLUDED.max_expiry_days,
                    updated_by       = EXCLUDED.updated_by,
                    updated_at       = now()",
        )
        .bind(policy.links_enabled)
        .bind(policy.drops_enabled)
        .bind(policy.require_password)
        .bind(policy.max_expiry_days.map(|d| d as i32))
        .bind(updated_by)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| Self::map_err("write", e))?;
        Ok(())
    }
}
