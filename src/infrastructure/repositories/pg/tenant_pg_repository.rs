//! PostgreSQL tenant directory (`auth.tenants`, `auth.tenant_hostnames`).
//!
//! Hostname resolution runs on every request in multi-tenant mode, so it
//! sits behind a short moka cache. Writes through this repository clear the
//! cache, so a suspension takes effect on the next request served by this
//! process; another process sees it within [`HOST_CACHE_TTL`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::application::ports::tenant_ports::{TenantDirectoryPort, TenantRecord};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::entities::tenant::{Tenant, TenantId, TenantState};
use crate::infrastructure::repositories::pg::pg_error;

/// Upper bound on how long another server process keeps serving a tenant
/// after it was suspended, or keeps refusing a hostname after it was added.
pub const HOST_CACHE_TTL: Duration = Duration::from_secs(15);

pub struct TenantPgRepository {
    pool: Arc<PgPool>,
    /// hostname → tenant, including negative answers (`None`), so an
    /// unknown-host flood does not reach the database per request.
    host_cache: moka::future::Cache<String, Option<Tenant>>,
}

impl TenantPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            host_cache: moka::future::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(HOST_CACHE_TTL)
                .build(),
        }
    }

    fn map_err(e: sqlx::Error) -> DomainError {
        if pg_error::is_transient(&e) {
            return DomainError::transient_backend("Tenant", format!("Database unavailable: {e}"));
        }
        if let sqlx::Error::Database(db) = &e
            && db.code().is_some_and(|c| c == "23505")
        {
            return DomainError::new(
                ErrorKind::AlreadyExists,
                "Tenant",
                "A tenant with this slug or hostname already exists",
            );
        }
        DomainError::database_error(format!("tenant directory: {e}"))
    }

    fn tenant_from_row(row: &sqlx::postgres::PgRow) -> Result<Tenant, DomainError> {
        let state: String = row.get("state");
        Ok(Tenant {
            id: TenantId(row.get::<Uuid, _>("id")),
            slug: row.get("slug"),
            display_name: row.get("display_name"),
            state: TenantState::parse(&state).ok_or_else(|| {
                DomainError::internal_error("Tenant", format!("unknown tenant state `{state}`"))
            })?,
        })
    }

    async fn records(&self, id: Option<TenantId>) -> Result<Vec<TenantRecord>, DomainError> {
        let rows = sqlx::query(
            r#"
            SELECT t.id, t.slug, t.display_name, t.state,
                   COALESCE(ARRAY(SELECT h.hostname FROM auth.tenant_hostnames h
                                   WHERE h.tenant_id = t.id ORDER BY h.hostname),
                            '{}') AS hostnames
              FROM auth.tenants t
             WHERE $1::uuid IS NULL OR t.id = $1
             ORDER BY t.created_at, t.slug
            "#,
        )
        .bind(id.map(|t| t.0))
        .fetch_all(&*self.pool)
        .await
        .map_err(Self::map_err)?;
        rows.iter()
            .map(|r| {
                Ok(TenantRecord {
                    tenant: Self::tenant_from_row(r)?,
                    hostnames: r.get("hostnames"),
                })
            })
            .collect()
    }
}

#[async_trait]
impl TenantDirectoryPort for TenantPgRepository {
    async fn resolve_hostname(&self, hostname: &str) -> Result<Option<Tenant>, DomainError> {
        let pool = Arc::clone(&self.pool);
        let host = hostname.to_string();
        self.host_cache
            .try_get_with(hostname.to_string(), async move {
                let row = sqlx::query(
                    r#"
                    SELECT t.id, t.slug, t.display_name, t.state
                      FROM auth.tenant_hostnames h
                      JOIN auth.tenants t ON t.id = h.tenant_id
                     WHERE h.hostname = $1
                    "#,
                )
                .bind(&host)
                .fetch_optional(&*pool)
                .await
                .map_err(Self::map_err)?;
                row.as_ref().map(Self::tenant_from_row).transpose()
            })
            .await
            .map_err(|e: Arc<DomainError>| {
                DomainError::new(e.kind, e.entity_type, e.message.clone())
            })
    }

    async fn list(&self) -> Result<Vec<TenantRecord>, DomainError> {
        self.records(None).await
    }

    async fn get(&self, id: TenantId) -> Result<Option<TenantRecord>, DomainError> {
        Ok(self.records(Some(id)).await?.into_iter().next())
    }

    async fn create(
        &self,
        slug: &str,
        display_name: &str,
        hostnames: &[String],
    ) -> Result<TenantRecord, DomainError> {
        let mut tx = self.pool.begin().await.map_err(Self::map_err)?;
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO auth.tenants (id, slug, display_name, state) VALUES ($1, $2, $3, 'active')",
        )
        .bind(id)
        .bind(slug)
        .bind(display_name)
        .execute(&mut *tx)
        .await
        .map_err(Self::map_err)?;
        for host in hostnames {
            sqlx::query("INSERT INTO auth.tenant_hostnames (hostname, tenant_id) VALUES ($1, $2)")
                .bind(host)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(Self::map_err)?;
        }
        tx.commit().await.map_err(Self::map_err)?;
        // A negative answer for one of these hostnames may be cached.
        self.host_cache.invalidate_all();
        self.get(TenantId(id)).await?.ok_or_else(|| {
            DomainError::internal_error("Tenant", "tenant vanished right after creation")
        })
    }

    async fn set_state(&self, id: TenantId, state: TenantState) -> Result<(), DomainError> {
        let done =
            sqlx::query("UPDATE auth.tenants SET state = $2, updated_at = now() WHERE id = $1")
                .bind(id.0)
                .bind(state.as_str())
                .execute(&*self.pool)
                .await
                .map_err(Self::map_err)?;
        if done.rows_affected() == 0 {
            return Err(DomainError::not_found("Tenant", id.to_string()));
        }
        self.host_cache.invalidate_all();
        Ok(())
    }
}
