//! Multi-tenant database isolation, against the REAL runtime setup.
//!
//! M1 gate: "DB isolation is tested with the real runtime role and a
//! reused pool. Missing or stale tenant context exposes nothing. DB
//! relationships reject cross-tenant references."
//!
//! Why a separate test binary: multi-tenant mode is a process-wide switch
//! (`tenant_context::set_multi_tenant`). Flipping it inside the lib's test
//! binary would change the behaviour of every other test running there
//! concurrently. Here it is this process's alone.
//!
//! What "real" means here:
//! - the pools come from `create_database_pools`, the function the server
//!   boots with, so the tenant hooks under test are the production ones;
//! - the database is owned by a migration role and the pools connect as a
//!   separate runtime role that owns nothing and has no BYPASSRLS — the
//!   boot check in `create_database_pools` refuses anything else, so the
//!   test cannot pass against a role that row-level security ignores;
//! - every pool has ONE connection, so each step runs on the connection
//!   the previous step used. A tenant setting that leaked across a
//!   checkout would show up as rows of the wrong tenant.
//!
//! The database `oxicloud_test_mt_isolation` and the two roles are
//! created on the test server and dropped/recreated on every run.
#![cfg(feature = "integration_tests")]

use oxicloud::common::config::AppConfig;
use oxicloud::common::tenant_context;
use oxicloud::domain::entities::tenant::{DEFAULT_TENANT_ID, TenantId};
use oxicloud::infrastructure::db::create_database_pools;
use oxicloud::integration_test_support::test_db_url;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

const DB: &str = "oxicloud_test_mt_isolation";
const OWNER: &str = "oxicloud_test_mt_owner";
const APP: &str = "oxicloud_test_mt_app";

fn url_as(base: &str, user: &str, db: &str) -> String {
    let mut u = url::Url::parse(base).expect("test DB url");
    u.set_username(user).expect("username");
    u.set_password(Some(user)).expect("password");
    u.set_path(&format!("/{db}"));
    u.to_string()
}

/// Fresh database owned by OWNER; APP exists and owns nothing.
async fn fresh_database() -> (String, String) {
    let admin = test_db_url();
    let mut conn = PgConnection::connect(&admin)
        .await
        .expect("admin connection");
    for stmt in [
        format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)"),
        format!(
            "DO $$ BEGIN
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{OWNER}') THEN
                 CREATE ROLE {OWNER} LOGIN PASSWORD '{OWNER}';
               END IF;
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{APP}') THEN
                 CREATE ROLE {APP} LOGIN PASSWORD '{APP}';
               END IF;
             END $$"
        ),
        format!("CREATE DATABASE {DB} OWNER {OWNER}"),
    ] {
        sqlx::raw_sql(&stmt).execute(&mut conn).await.expect(&stmt);
    }
    (url_as(&admin, OWNER, DB), url_as(&admin, APP, DB))
}

async fn visible_blobs(pool: &PgPool, hashes: &[String]) -> Vec<String> {
    let mut v: Vec<String> =
        sqlx::query_scalar("SELECT hash::text FROM storage.blobs WHERE hash = ANY($1)")
            .bind(hashes)
            .fetch_all(pool)
            .await
            .expect("select blobs");
    v.sort();
    v
}

async fn connection_tenant(pool: &PgPool) -> Option<Uuid> {
    sqlx::query_scalar("SELECT auth.current_tenant_id()")
        .fetch_one(pool)
        .await
        .expect("current_tenant_id")
}

#[tokio::test]
async fn runtime_role_with_reused_pool_exposes_nothing_without_the_right_tenant() {
    let (owner_url, app_url) = fresh_database().await;

    let mut cfg = AppConfig::default();
    cfg.database.connection_string = app_url;
    cfg.database.migration_connection_string = Some(owner_url.clone());
    cfg.database.max_connections = 1;
    cfg.database.min_connections = 1;
    cfg.database.maintenance_max_connections = 1;
    cfg.database.maintenance_min_connections = 1;
    cfg.tenancy.multi_tenant = true;
    // Migrates as OWNER, grants APP, and refuses to start unless APP is a
    // non-owner without BYPASSRLS — the same checks the server boots with.
    let pools = create_database_pools(&cfg)
        .await
        .expect("multi-tenant boot checks on the runtime role");
    let pool = &pools.primary;

    // Seed as the owner (not bound by RLS; see the migration's header).
    let owner = PgPool::connect(&owner_url).await.expect("owner pool");
    let a = TenantId(Uuid::new_v4());
    let b = TenantId(Uuid::new_v4());
    for (t, slug) in [(a, "iso-a"), (b, "iso-b")] {
        sqlx::query("INSERT INTO auth.tenants (id, slug, display_name) VALUES ($1, $2, $2)")
            .bind(t.0)
            .bind(slug)
            .execute(&owner)
            .await
            .expect("seed tenant");
    }
    let h = |c: char| c.to_string().repeat(64);
    let (ha, hb, hd) = (h('a'), h('b'), h('d'));
    for (t, hash) in [(a, &ha), (b, &hb), (DEFAULT_TENANT_ID, &hd)] {
        sqlx::query("INSERT INTO storage.blobs (hash, size, tenant_id) VALUES ($1, 1, $2)")
            .bind(hash)
            .bind(t.0)
            .execute(&owner)
            .await
            .expect("seed blob");
    }
    let run_a = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO jobs.recoverable_runs
           (id, job_name, status, started_at, last_progress_at, tenant_id)
         VALUES ($1, 'iso_test', 'Completed', now(), now(), $2)",
    )
    .bind(run_a)
    .bind(a.0)
    .execute(&owner)
    .await
    .expect("seed run");
    let group_a = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO auth.subject_groups (id, name, tenant_id) VALUES ($1, 'iso-group', $2)",
    )
    .bind(group_a)
    .bind(a.0)
    .execute(&owner)
    .await
    .expect("seed group");
    let all = vec![ha.clone(), hb.clone(), hd.clone()];

    // 1. Each tenant sees only its own row — on the same single connection.
    assert_eq!(
        tenant_context::scope(a, visible_blobs(pool, &all)).await,
        vec![ha.clone()]
    );
    assert_eq!(
        tenant_context::scope(b, visible_blobs(pool, &all)).await,
        vec![hb.clone()]
    );

    // 2. Missing context right after a tenant used the connection: the
    //    checkout hook must have cleared it, so nothing is visible — not
    //    B's rows (stale), and not the default tenant's (no fallback).
    assert_eq!(connection_tenant(pool).await, None);
    assert!(visible_blobs(pool, &all).await.is_empty());

    // 3. A plain tokio::spawn drops the task-local tenant. Inside A's
    //    scope, such a task still sees nothing — a forgotten
    //    `tenant_context::spawn` fails closed, never open.
    let (p, hs) = (pool.clone(), all.clone());
    let leaked = tenant_context::scope(a, async move {
        tokio::spawn(async move { visible_blobs(&p, &hs).await })
            .await
            .expect("join")
    })
    .await;
    assert!(leaked.is_empty(), "spawned task saw {leaked:?}");

    // 4. A task dropped mid-scope (a cancelled request) does not leave its
    //    tenant on the connection either.
    {
        let fut = tenant_context::scope(a, async {
            let mut c = pool.acquire().await.expect("acquire");
            sqlx::query("SELECT 1").execute(&mut *c).await.expect("q");
            std::future::pending::<()>().await;
        });
        let _ = tokio::time::timeout(std::time::Duration::from_millis(200), fut).await;
    }
    assert!(visible_blobs(pool, &all).await.is_empty());
    assert_eq!(
        tenant_context::scope(b, visible_blobs(pool, &all)).await,
        vec![hb.clone()]
    );

    // 5. Writes: a tenant cannot write a row stamped with another tenant,
    //    and without context it cannot write at all.
    let foreign_insert = tenant_context::scope(a, async {
        sqlx::query("INSERT INTO storage.blobs (hash, size, tenant_id) VALUES ($1, 1, $2)")
            .bind(h('e'))
            .bind(b.0)
            .execute(pool)
            .await
    })
    .await;
    assert!(foreign_insert.is_err(), "A wrote a row as B");
    let no_context_insert = sqlx::query("INSERT INTO storage.blobs (hash, size) VALUES ($1, 1)")
        .bind(h('f'))
        .execute(pool)
        .await;
    assert!(no_context_insert.is_err(), "wrote a row with no tenant");
    // ...and cannot touch another tenant's row: the UPDATE matches nothing.
    let touched = tenant_context::scope(a, async {
        sqlx::query("UPDATE storage.blobs SET ref_count = 7 WHERE hash = $1")
            .bind(&hb)
            .execute(pool)
            .await
            .expect("update")
            .rows_affected()
    })
    .await;
    assert_eq!(touched, 0);

    // 6. Relationships reject cross-tenant references: B cannot attach a
    //    finding to A's job run, even naming A's run id directly. The
    //    composite FK (run_id, tenant_id) has no matching parent in B.
    let cross_fk = tenant_context::scope(b, async {
        sqlx::query(
            "INSERT INTO jobs.run_findings (run_id, kind, severity) VALUES ($1, 'x', 'info')",
        )
        .bind(run_a)
        .execute(pool)
        .await
    })
    .await;
    match cross_fk {
        Err(sqlx::Error::Database(e)) => assert_eq!(e.code().as_deref(), Some("23503")),
        other => panic!("cross-tenant reference was not rejected by a FK: {other:?}"),
    }
    // Control: the same insert in A's own context is accepted.
    tenant_context::scope(a, async {
        sqlx::query(
            "INSERT INTO jobs.run_findings (run_id, kind, severity) VALUES ($1, 'x', 'info')",
        )
        .bind(run_a)
        .execute(pool)
        .await
        .expect("same-tenant finding")
    })
    .await;

    // 6b. Grants are polymorphic, so a trigger stands in for the FK. B
    //     cannot grant to A's group, although A's group is INVISIBLE to B
    //     under row-level security. The trigger must look past RLS
    //     (SECURITY DEFINER): run as the caller, it read A's group as
    //     "does not exist" and let the grant through. Caught in M1 when
    //     the trigger was relaxed to admit dangling ids (next assertion).
    let grant = |subject: Uuid| {
        sqlx::query(
            "INSERT INTO storage.role_grants
               (subject_type, subject_id, resource_type, resource_id, role, granted_by)
             VALUES ('group', $1, 'folder', $2, 'viewer', $3)",
        )
        .bind(subject)
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .execute(pool)
    };
    match tenant_context::scope(b, grant(group_a)).await {
        Err(sqlx::Error::Database(e)) => assert_eq!(e.code().as_deref(), Some("23503")),
        other => panic!("B granted to A's group: {other:?}"),
    }
    //     A grant naming parties that do not exist is accepted, as before
    //     multi-tenancy: grants never had a foreign key, and a row naming
    //     nothing exposes nothing.
    tenant_context::scope(b, grant(Uuid::new_v4()))
        .await
        .expect("dangling grant keeps its legacy behaviour");

    // 7. The maintenance pool (jobs) carries the same hooks.
    let m = &pools.maintenance;
    assert!(visible_blobs(m, &all).await.is_empty());
    assert_eq!(
        tenant_context::scope(a, visible_blobs(m, &all)).await,
        vec![ha.clone()]
    );
    assert!(visible_blobs(m, &all).await.is_empty());

    // 8. Every table added later is held to the same rule. A table in an
    //    application schema is either tenant-scoped — a `tenant_id`
    //    column, row-level security on, the `tenant_isolation` policy —
    //    or one of the few platform tables, listed here by name. Added in
    //    M2 with `storage.file_versions`: a new table that forgot the
    //    tenant column or the policy would otherwise pass every other
    //    test here, because none of them seeds it.
    const PLATFORM_TABLES: &[&str] = &[
        "auth.tenants",
        "auth.tenant_hostnames",
        "auth.admin_settings",
        "storage.drive_policy_defaults",
    ];
    let unscoped: Vec<String> = sqlx::query_scalar(
        "SELECT n.nspname || '.' || c.relname
           FROM pg_class c
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.relkind IN ('r', 'p')
            AND n.nspname IN ('auth', 'storage', 'caldav', 'carddav', 'audio',
                              'faces', 'jobs', 'notif', 'collab')
            AND NOT (n.nspname || '.' || c.relname = ANY($1))
            AND NOT (
                EXISTS (SELECT 1 FROM pg_attribute a
                         WHERE a.attrelid = c.oid AND a.attname = 'tenant_id'
                           AND NOT a.attisdropped)
                AND c.relrowsecurity
                AND EXISTS (SELECT 1 FROM pg_policy p
                             WHERE p.polrelid = c.oid AND p.polname = 'tenant_isolation'))
          ORDER BY 1",
    )
    .bind(PLATFORM_TABLES)
    .fetch_all(&owner)
    .await
    .expect("scan tables");
    assert!(
        unscoped.is_empty(),
        "tables neither tenant-scoped nor listed as platform tables: {unscoped:?}"
    );

    // 9. ...and every foreign key between two tenant-scoped tables carries
    //    the tenant, so a cross-tenant reference is a constraint violation
    //    rather than a policy question (step 6, generalised). The
    //    `<table>_tenant_fk` keys to auth.tenants are the tenant column
    //    itself.
    let single_column_fks: Vec<String> = sqlx::query_scalar(
        "SELECT c.conrelid::regclass::text || '.' || c.conname
           FROM pg_constraint c
          WHERE c.contype = 'f'
            AND c.confrelid <> 'auth.tenants'::regclass
            AND EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.conrelid
                          AND a.attname = 'tenant_id' AND NOT a.attisdropped)
            AND EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.confrelid
                          AND a.attname = 'tenant_id' AND NOT a.attisdropped)
            AND NOT EXISTS (SELECT 1 FROM pg_attribute a
                             WHERE a.attrelid = c.conrelid AND a.attname = 'tenant_id'
                               AND a.attnum = ANY(c.conkey))
          ORDER BY 1",
    )
    .fetch_all(&owner)
    .await
    .expect("scan foreign keys");
    assert!(
        single_column_fks.is_empty(),
        "foreign keys between tenant-scoped tables without tenant_id: {single_column_fks:?}"
    );

    pools.primary.close().await;
    pools.maintenance.close().await;
    owner.close().await;
}
