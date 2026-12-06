use crate::common::config::AppConfig;
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::time::Duration;
use uuid::Uuid;

/// Database initialization error.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DbError(String);

type Result<T> = std::result::Result<T, DbError>;

/// Segmented database pools.
///
/// `primary` is used for all user-facing request paths (REST, WebDAV, CalDAV,
/// CardDAV).  `maintenance` is a smaller, isolated pool reserved for
/// background / batch operations (verify_integrity, garbage_collect,
/// update_all_users_storage_usage, trash cleanup) so they can never starve
/// interactive requests.
pub struct DbPools {
    /// Pool for user-facing request paths.
    pub primary: PgPool,
    /// Pool for background / batch maintenance tasks.
    pub maintenance: PgPool,
}

/// Connection string with the password replaced by `redacted` for
/// logging. The username stays visible — it is not a secret, and
/// telling apart "wrong user" from "wrong password" is exactly what
/// this log line is for; the marker still shows a password WAS set.
///
/// Parsed with the same `url` crate sqlx uses for `PgConnectOptions`,
/// so every accepted connection string round-trips here; anything the
/// parser rejects (e.g. a raw `/` in the password — libpq requires
/// %2F) is replaced wholesale, never echoed.
/// The previous version only PREPENDED a `[user]:[pass]@` marker after
/// the scheme, leaving the real credentials in the log line.
fn redact_db_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut parsed) => {
            if parsed.password().is_some() {
                // Cannot fail: a password was parsed, so the URL has an
                // authority.
                let _ = parsed.set_password(Some("redacted"));
            }
            parsed.to_string()
        }
        Err(_) => "[unparseable database URL]".to_string(),
    }
}

/// Create both the primary and maintenance database pools.
///
/// Pending migrations are applied via the primary pool on startup.
/// The maintenance pool shares the same connection string but has its
/// own, smaller budget.
pub async fn create_database_pools(config: &AppConfig) -> Result<DbPools> {
    let multi_tenant = config.tenancy.multi_tenant;
    crate::common::tenant_context::set_multi_tenant(multi_tenant);

    tracing::info!(
        "Initializing PostgreSQL connections with URL: {}",
        redact_db_url(&config.database.connection_string)
    );

    let primary = create_pool_with_retries(
        &config.database.connection_string,
        config.database.max_connections,
        config.database.min_connections,
        config.database.connect_timeout_secs,
        config.database.idle_timeout_secs,
        config.database.max_lifetime_secs,
        config.database.statement_timeout_secs,
        "primary",
        multi_tenant,
    )
    .await?;

    // Migrations run as the OWNING role when one is configured, so the
    // runtime role can be a non-owner that row-level security binds. That
    // pool carries no tenant hook: a migration must see every tenant.
    let migration_pool = match config.database.migration_connection_string.as_deref() {
        Some(url) => {
            tracing::info!(
                "Running migrations as a separate role: {}",
                redact_db_url(url)
            );
            Some(
                PgPoolOptions::new()
                    .max_connections(2)
                    .acquire_timeout(Duration::from_secs(config.database.connect_timeout_secs))
                    .connect(url)
                    .await
                    .map_err(|e| DbError(format!("migration role connection failed: {e}")))?,
            )
        }
        None => None,
    };
    let schema_pool = migration_pool.as_ref().unwrap_or(&primary);

    tracing::info!("Running database migrations...");
    if let Err(e) = run_migrations(schema_pool).await {
        return Err(DbError(format!(
            "Database migrations failed: {}. \
             Check the migrations/ directory for issues.",
            e
        )));
    }
    tracing::info!("Database migrations complete");

    if let Some(mig) = migration_pool.as_ref() {
        grant_runtime_privileges(mig, &primary).await?;
    }

    use crate::common::username_migration::{
        UsernameCaseCheck, apply_auto_renames, format_refusal_message_collisions,
        verify_all_usernames_lowercase,
    };
    // Every tenant's accounts: run on the schema pool, which is the
    // unrestricted owner when the roles are split.
    match verify_all_usernames_lowercase(schema_pool).await {
        Ok(UsernameCaseCheck::Clean) => {}
        Ok(UsernameCaseCheck::AutoRenamable(accounts)) => {
            let count = accounts.len();
            if let Err(e) = apply_auto_renames(schema_pool, &accounts).await {
                return Err(DbError(format!(
                    "username lowercase auto-rename failed at boot: {e}. \
                     Run `oxicloud migrate lowercase-usernames --dry-run` to \
                     inspect the current state, then apply manually."
                )));
            }
            tracing::info!(
                target: "audit",
                event = "user.usernames_lowercased_on_boot_summary",
                renamed = count,
                "auto-lowercased {count} non-colliding mixed-case username(s) at boot",
            );
        }
        Ok(UsernameCaseCheck::Collisions(groups)) => {
            return Err(DbError(format_refusal_message_collisions(&groups)));
        }
        Err(msg) => return Err(DbError(msg)),
    }

    if let Some(mig) = migration_pool {
        mig.close().await;
    }

    if multi_tenant {
        verify_multi_tenant_database(&primary).await?;
        register_default_hostnames(&primary, &config.tenancy.default_hostnames).await?;
    }

    // Maintenance pool: no statement_timeout (0) — batch jobs (integrity
    // scans, GC) may legitimately run long and must not be killed by the
    // interactive-request cap. It carries the same tenant hook: a job runs
    // for one tenant at a time (see `infrastructure::scheduler`).
    let maintenance = create_pool_with_retries(
        &config.database.connection_string,
        config.database.maintenance_max_connections,
        config.database.maintenance_min_connections,
        config.database.connect_timeout_secs,
        config.database.idle_timeout_secs,
        config.database.max_lifetime_secs,
        0,
        "maintenance",
        multi_tenant,
    )
    .await?;

    tracing::info!(
        "Database pools ready — primary: {} max / {} min, maintenance: {} max / {} min",
        config.database.max_connections,
        config.database.min_connections,
        config.database.maintenance_max_connections,
        config.database.maintenance_min_connections,
    );

    Ok(DbPools {
        primary,
        maintenance,
    })
}

/// Schemas the application reads and writes. The runtime role gets DML on
/// their tables and nothing else: no ownership, so no DDL and no exemption
/// from row-level security.
const APP_SCHEMAS: &[&str] = &[
    "auth", "storage", "caldav", "carddav", "audio", "faces", "notif", "collab", "jobs",
];

/// Give the runtime role (the primary pool's user) what the server needs,
/// as the owning role. Re-run every boot so tables added by a new
/// migration are covered without an operator step. Idempotent.
async fn grant_runtime_privileges(migration: &PgPool, runtime: &PgPool) -> Result<()> {
    let runtime_role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(runtime)
        .await
        .map_err(|e| DbError(format!("cannot read runtime role: {e}")))?;
    let owner_role: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(migration)
        .await
        .map_err(|e| DbError(format!("cannot read migration role: {e}")))?;
    if runtime_role == owner_role {
        tracing::warn!(
            "OXICLOUD_DB_MIGRATION_CONNECTION_STRING uses the same role as the runtime \
             connection ({runtime_role}); nothing to grant"
        );
        return Ok(());
    }
    let quoted: String = sqlx::query_scalar("SELECT quote_ident($1)")
        .bind(&runtime_role)
        .fetch_one(migration)
        .await
        .map_err(|e| DbError(format!("cannot quote runtime role: {e}")))?;
    let schemas = APP_SCHEMAS.join(", ");
    for stmt in [
        format!("GRANT USAGE ON SCHEMA {schemas} TO {quoted}"),
        format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schemas} TO {quoted}"
        ),
        format!("GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {schemas} TO {quoted}"),
        format!("GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA {schemas} TO {quoted}"),
    ] {
        sqlx::query(&stmt)
            .execute(migration)
            .await
            .map_err(|e| DbError(format!("granting runtime privileges failed ({stmt}): {e}")))?;
    }
    tracing::info!(
        target: "audit",
        event = "db.runtime_role_granted",
        runtime_role = %runtime_role,
        owner_role = %owner_role,
        "runtime role granted DML on the application schemas",
    );
    Ok(())
}

/// Refuse to serve multiple tenants on a database that could not keep
/// them apart. Each check names a way row-level security would silently
/// not apply. Fails loudly rather than degrading.
async fn verify_multi_tenant_database(pool: &PgPool) -> Result<()> {
    let fail = |e: sqlx::Error| DbError(format!("multi-tenant database check failed: {e}"));
    // One connection for the whole probe: the empty-setting check must see
    // the setting it just wrote.
    let mut conn = pool.acquire().await.map_err(fail)?;
    let row: (i32, bool, bool, String, i64) = sqlx::query_as(
        r#"
        SELECT current_setting('server_version_num')::int,
               r.rolsuper,
               r.rolbypassrls,
               r.rolname::text,
               (SELECT count(*)
                  FROM pg_class c
                  JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relowner = r.oid
                   AND c.relrowsecurity
                   AND n.nspname IN ('auth', 'storage'))
          FROM pg_roles r
         WHERE r.rolname = current_user
        "#,
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(fail)?;
    sqlx::query("SELECT set_config('oxicloud.tenant_id', '', false)")
        .execute(&mut *conn)
        .await
        .map_err(fail)?;
    let empty_tenant: Option<String> = sqlx::query_scalar("SELECT auth.current_tenant_id()::text")
        .fetch_one(&mut *conn)
        .await
        .map_err(fail)?;
    // Hand the connection back with the caller's own tenant setting.
    set_connection_tenant(&mut conn).await.map_err(fail)?;
    drop(conn);
    let (version, superuser, bypass, role, owned) = row;

    let mut problems = Vec::new();
    if version < 150000 {
        problems.push(format!(
            "PostgreSQL {version} is too old: multi-tenant mode needs 15+ (security_invoker views, \
             tenant-preserving ON DELETE SET NULL)"
        ));
    }
    if superuser {
        problems.push(format!(
            "runtime role `{role}` is a superuser, which bypasses row-level security"
        ));
    }
    if bypass {
        problems.push(format!("runtime role `{role}` has BYPASSRLS"));
    }
    if owned > 0 {
        problems.push(format!(
            "runtime role `{role}` owns {owned} tenant-scoped table(s); an owner is not bound by \
             row-level security. Set OXICLOUD_DB_MIGRATION_CONNECTION_STRING to the owning role \
             and connect the server as a separate role"
        ));
    }
    if empty_tenant.is_some() {
        problems.push("an empty tenant setting does not read as \"no tenant\"".to_string());
    }
    if !problems.is_empty() {
        for p in &problems {
            tracing::error!(target: "audit", event = "tenancy.database_rejected", reason = %p, "🚫 {p}");
        }
        return Err(DbError(format!(
            "multi-tenant mode refused: {}",
            problems.join("; ")
        )));
    }
    tracing::info!(
        target: "audit",
        event = "tenancy.database_verified",
        runtime_role = %role,
        "multi-tenant database checks passed (non-owner, no BYPASSRLS, PG {version})",
    );
    Ok(())
}

/// Register `OXICLOUD_DEFAULT_TENANT_HOSTNAMES` for the default tenant.
/// Idempotent. A hostname already registered to ANOTHER tenant is a boot
/// error, never a silent re-assignment: moving a hostname moves every
/// browser session and client pointed at it.
async fn register_default_hostnames(pool: &PgPool, hostnames: &[String]) -> Result<()> {
    use crate::application::ports::tenant_ports::normalize_hostname;
    use crate::domain::entities::tenant::DEFAULT_TENANT_ID;
    for raw in hostnames {
        let host = normalize_hostname(raw).ok_or_else(|| {
            DbError(format!(
                "OXICLOUD_DEFAULT_TENANT_HOSTNAMES: invalid hostname `{raw}`"
            ))
        })?;
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO auth.tenant_hostnames (hostname, tenant_id) VALUES ($1, $2) \
             ON CONFLICT (hostname) DO UPDATE SET hostname = EXCLUDED.hostname \
             RETURNING tenant_id",
        )
        .bind(&host)
        .bind(DEFAULT_TENANT_ID.0)
        .fetch_one(pool)
        .await
        .map_err(|e| DbError(format!("registering default tenant hostname `{host}`: {e}")))?;
        if owner != DEFAULT_TENANT_ID.0 {
            return Err(DbError(format!(
                "OXICLOUD_DEFAULT_TENANT_HOSTNAMES: `{host}` is registered to tenant {owner}, \
                 not the default tenant"
            )));
        }
    }
    if hostnames.is_empty() {
        tracing::warn!(
            "multi-tenant mode with no OXICLOUD_DEFAULT_TENANT_HOSTNAMES: the platform tenant \
             is reachable only on hostnames already registered in auth.tenant_hostnames"
        );
    }
    Ok(())
}

/// Internal helper: create a single pool with retry logic.
#[allow(clippy::too_many_arguments)]
async fn create_pool_with_retries(
    connection_string: &str,
    max_connections: u32,
    min_connections: u32,
    connect_timeout_secs: u64,
    idle_timeout_secs: u64,
    max_lifetime_secs: u64,
    statement_timeout_secs: u64,
    label: &str,
    multi_tenant: bool,
) -> Result<PgPool> {
    let mut attempt = 0;
    const MAX_ATTEMPTS: usize = 5;

    while attempt < MAX_ATTEMPTS {
        attempt += 1;
        tracing::info!(
            "PostgreSQL {} pool connection attempt #{}/{}",
            label,
            attempt,
            MAX_ATTEMPTS
        );

        let mut opts = PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(min_connections)
            .acquire_timeout(Duration::from_secs(connect_timeout_secs))
            .idle_timeout(Duration::from_secs(idle_timeout_secs))
            .max_lifetime(Duration::from_secs(max_lifetime_secs))
            // Skip the liveness ping sqlx issues on every acquire() (on by
            // default): with warm min_connections and a bounded max_lifetime,
            // that extra round-trip per checkout costs more than the rare dead
            // connection it catches. A stale socket surfaces as a query error
            // and the pool recycles it either way.
            .test_before_acquire(false);

        // Bound the worst-case query: `SET statement_timeout` on every new
        // connection caps how long any single statement may run, so a runaway
        // query can't pin a pool slot and starve interactive requests. `0`
        // disables it (maintenance pool). statement_timeout's integer value is
        // milliseconds.
        //
        // The same hook writes the tenant the connection serves
        // (`common::tenant_context`): row-level security filters on it.
        let stmt_ms = statement_timeout_secs.saturating_mul(1000);
        opts = opts.after_connect(move |conn, _meta| {
            Box::pin(async move {
                use sqlx::Executor;
                if stmt_ms > 0 {
                    conn.execute(format!("SET statement_timeout = {stmt_ms}").as_str())
                        .await?;
                }
                set_connection_tenant(conn).await?;
                Ok(())
            })
        });
        // Single-tenant mode: every connection serves the default tenant, set
        // once above, so checkouts cost nothing extra. Multi-tenant mode:
        // rewrite the tenant on EVERY checkout — including to "none" — so a
        // pooled connection can never carry a previous task's tenant. One
        // round trip per checkout; see docs/architecture/multi-tenancy.md.
        if multi_tenant {
            opts = opts.before_acquire(|conn, _meta| {
                Box::pin(async move {
                    set_connection_tenant(conn).await?;
                    Ok(true)
                })
            });
        }

        match opts.connect(connection_string).await {
            Ok(pool) => match sqlx::query("SELECT 1").execute(&pool).await {
                Ok(_) => {
                    tracing::info!("PostgreSQL {} pool established successfully", label);
                    return Ok(pool);
                }
                Err(e) => {
                    tracing::error!("Error verifying {} pool connection: {}", label, e);
                    if attempt >= MAX_ATTEMPTS {
                        return Err(DbError(format!(
                            "Error verifying PostgreSQL {} pool connection: {}",
                            label, e
                        )));
                    }
                }
            },
            Err(e) => {
                tracing::error!(
                    "Error connecting to PostgreSQL {} pool (attempt {}/{}): {}",
                    label,
                    attempt,
                    MAX_ATTEMPTS,
                    e
                );
                if attempt >= MAX_ATTEMPTS {
                    return Err(DbError(format!(
                        "Error in PostgreSQL {} pool connection: {}",
                        label, e
                    )));
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }

    Err(DbError(format!(
        "Could not establish PostgreSQL {} pool connection after {} attempts",
        label, MAX_ATTEMPTS
    )))
}

/// Write the current task's tenant to the connection. Runs inside the
/// acquiring task (sqlx polls the acquire hooks in the caller's future), so
/// it reads that task's `tenant_context`.
async fn set_connection_tenant(
    conn: &mut sqlx::PgConnection,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('oxicloud.tenant_id', $1, false)")
        .bind(crate::common::tenant_context::connection_setting())
        .execute(conn)
        .await?;
    Ok(())
}

/// Run pending migrations from the `migrations/` directory.
///
/// Uses sqlx's built-in migration system which tracks applied migrations
/// in a `_sqlx_migrations` table. Each migration runs in its own transaction.
/// Migration files are embedded at compile time via `sqlx::migrate!()`.
async fn run_migrations(pool: &PgPool) -> Result<()> {
    match sqlx::migrate!().run(pool).await {
        Ok(()) => Ok(()),
        Err(e) => Err(DbError(format_error_chain("Migration error", &e))),
    }
}

/// Format an error and every wrapped `source()` cause on a single line.
///
/// sqlx's `MigrateError::Execute` wraps the underlying `sqlx::Error::Database`
/// which in turn carries the PG `DETAIL` (e.g. `Key (version)=(20260803000000)`
/// for a duplicate-key on `_sqlx_migrations_pkey`). The default `Display`
/// only renders the outermost layer, so the operationally-critical hint
/// gets buried. Walking the chain surfaces it without needing to bump
/// `RUST_LOG` to debug.
fn format_error_chain(prefix: &str, e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = format!("{prefix}: {e}");
    let mut cur = e.source();
    while let Some(c) = cur {
        out.push_str(" -> ");
        out.push_str(&c.to_string());
        cur = c.source();
    }
    out
}

#[cfg(test)]
mod redact_tests {
    use super::redact_db_url;

    #[test]
    fn password_is_replaced_username_stays() {
        assert_eq!(
            redact_db_url("postgres://oxicloud:s3cr3t@127.0.0.1:5435/oxicloud"),
            "postgres://oxicloud:redacted@127.0.0.1:5435/oxicloud"
        );
    }

    #[test]
    fn username_without_password_is_unchanged() {
        assert_eq!(
            redact_db_url("postgres://oxicloud@127.0.0.1/db"),
            "postgres://oxicloud@127.0.0.1/db"
        );
    }

    #[test]
    fn percent_encoded_password_is_replaced() {
        assert_eq!(
            redact_db_url("postgres://u:p%2Fa%40ss@host/db"),
            "postgres://u:redacted@host/db"
        );
    }

    #[test]
    fn url_without_credentials_is_unchanged() {
        assert_eq!(
            redact_db_url("postgres://127.0.0.1:5435/oxicloud"),
            "postgres://127.0.0.1:5435/oxicloud"
        );
    }

    #[test]
    fn at_sign_in_query_does_not_confuse_redaction() {
        assert_eq!(
            redact_db_url("postgres://host/db?options=-c%20app=a@b"),
            "postgres://host/db?options=-c%20app=a@b"
        );
    }

    /// A raw `/` in the password is not a valid URI (libpq's connection
    /// URI spec requires %2F) and the parser — the same one sqlx uses —
    /// rejects it. A log redactor must NEVER echo input it could not
    /// parse, or the very string it failed on leaks.
    #[test]
    fn unparseable_input_never_echoes_the_value() {
        assert_eq!(
            redact_db_url("postgres://u:pa/ss@host/db"),
            "[unparseable database URL]"
        );
        assert_eq!(redact_db_url("not a url"), "[unparseable database URL]");
    }
}
