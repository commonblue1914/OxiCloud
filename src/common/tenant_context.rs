//! The tenant a piece of work runs for — carried implicitly, enforced by
//! the database.
//!
//! See `docs/architecture/multi-tenancy.md`. In short:
//!
//! * A request's tenant is resolved once, from its registered hostname,
//!   by `interfaces::middleware::tenant::tenant_layer`, which runs the rest
//!   of the request inside [`scope`].
//! * Every database connection the server checks out of its pools is told
//!   that tenant (`oxicloud.tenant_id`, see `infrastructure::db`), and
//!   PostgreSQL row-level security filters every tenant-owned table on it.
//! * The blob backend routes to the tenant's own namespace the same way.
//!
//! So the roughly 900 queries in the repositories need no tenant argument:
//! the tenant travels with the task, and a query run with no tenant sees
//! nothing.
//!
//! ## The two modes
//!
//! **Single-tenant** (the default, `OXICLOUD_MULTI_TENANT` unset): there
//! is one tenant, so the ambient tenant is the default tenant whether or
//! not a scope set it. Nothing upstream changes.
//!
//! **Multi-tenant**: there is no fallback. Work outside a scope has no
//! tenant, its connections carry the empty tenant, and row-level security
//! returns nothing — it fails closed. Anything that legitimately runs
//! outside a request (jobs, spawned follow-up work) must say which tenant
//! it runs for with [`scope`] or [`spawn`].
//!
//! ## Spawned tasks lose the scope
//!
//! `tokio::task_local!` does not cross `tokio::spawn`. In multi-tenant
//! mode a task spawned from a request handler runs with NO tenant, which
//! is safe (it sees nothing) but usually not what the caller meant. Use
//! [`spawn`] to carry the caller's tenant into the new task.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::domain::entities::tenant::{DEFAULT_TENANT_ID, TenantId};

tokio::task_local! {
    static CURRENT_TENANT: TenantId;
    static PLATFORM_SCOPE: ();
}

/// The connection setting for [`platform_scope`]. Never produced by a
/// request: the tenant layer only ever scopes to a concrete tenant.
pub const PLATFORM_SETTING: &str = "*";

static MULTI_TENANT: AtomicBool = AtomicBool::new(false);

/// Set once at boot from `OXICLOUD_MULTI_TENANT`.
pub fn set_multi_tenant(enabled: bool) {
    MULTI_TENANT.store(enabled, Ordering::SeqCst);
}

/// Whether the server runs in multi-tenant mode.
pub fn is_multi_tenant() -> bool {
    MULTI_TENANT.load(Ordering::Relaxed)
}

/// The tenant the current task runs for, or `None` when there is none.
///
/// Single-tenant mode always answers the default tenant. Multi-tenant mode
/// answers only what an enclosing [`scope`] set.
pub fn current() -> Option<TenantId> {
    resolve(is_multi_tenant())
}

fn resolve(multi_tenant: bool) -> Option<TenantId> {
    match CURRENT_TENANT.try_with(|t| *t) {
        Ok(t) => Some(t),
        Err(_) if !multi_tenant => Some(DEFAULT_TENANT_ID),
        Err(_) => None,
    }
}

/// Whether data of `tenant` may be served to the current task: true only
/// when the task runs for exactly that tenant. A task with no tenant
/// admits nothing.
pub fn admits(tenant: TenantId) -> bool {
    current() == Some(tenant)
}

/// The value written to the connection's `oxicloud.tenant_id`: the tenant
/// as text, or the empty string for "no tenant", which the SQL function
/// `auth.current_tenant_id()` reads as NULL.
pub fn connection_setting() -> String {
    if is_multi_tenant() && CURRENT_TENANT.try_with(|_| ()).is_err() && in_platform_scope() {
        return PLATFORM_SETTING.to_string();
    }
    setting_for(current())
}

fn in_platform_scope() -> bool {
    PLATFORM_SCOPE.try_with(|_| ()).is_ok()
}

/// Run `fut` as a platform sweep: its database connections see the rows of
/// EVERY tenant (`oxicloud.tenant_id = '*'`), and may update or delete
/// them, but it has no tenant — `current()` is `None`, so it cannot mint a
/// token, reach a blob namespace, or insert a row without naming its tenant.
///
/// For system loops that are pure SQL over rows that already exist: the
/// folder-etag flush, session last-seen stamps, liveness gauges. Anything
/// that touches blobs or creates rows runs per tenant instead (the job
/// scheduler does this for every registered job). A tenant scope inside a
/// platform scope wins.
pub async fn platform_scope<F: Future>(fut: F) -> F::Output {
    PLATFORM_SCOPE.scope((), fut).await
}

fn setting_for(tenant: Option<TenantId>) -> String {
    tenant.map(|t| t.to_string()).unwrap_or_default()
}

/// Run `fut` for `tenant`. Database work and blob I/O inside it, including
/// in nested futures, are confined to that tenant.
pub async fn scope<F: Future>(tenant: TenantId, fut: F) -> F::Output {
    CURRENT_TENANT.scope(tenant, fut).await
}

/// Run a synchronous closure for `tenant` — used to poll a response body
/// that outlives the handler's async scope.
pub fn sync_scope<R>(tenant: TenantId, f: impl FnOnce() -> R) -> R {
    CURRENT_TENANT.sync_scope(tenant, f)
}

/// `tokio::spawn`, carrying the caller's tenant into the new task. With no
/// tenant in scope the task runs without one, exactly as a plain spawn.
pub fn spawn<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match CURRENT_TENANT.try_with(|t| *t) {
        Ok(t) => tokio::spawn(CURRENT_TENANT.scope(t, fut)),
        Err(_) => tokio::spawn(fut),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    // `resolve` takes the mode as an argument so these tests never flip
    // the process-wide flag under other tests running in parallel.

    #[tokio::test]
    async fn single_tenant_mode_falls_back_to_the_default_tenant() {
        let other = TenantId(Uuid::new_v4());
        assert_eq!(resolve(false), Some(DEFAULT_TENANT_ID));
        assert_eq!(scope(other, async { resolve(false) }).await, Some(other));
    }

    /// Multi-tenant mode must fail closed outside a scope: no fallback to
    /// the default tenant, and the connection gets the empty tenant.
    #[tokio::test]
    async fn multi_tenant_mode_has_no_fallback() {
        let other = TenantId(Uuid::new_v4());
        assert_eq!(resolve(true), None);
        assert_eq!(setting_for(resolve(true)), "");
        assert_eq!(scope(other, async { resolve(true) }).await, Some(other));
        assert_eq!(
            scope(other, async { setting_for(resolve(true)) }).await,
            other.to_string()
        );
        assert_eq!(sync_scope(other, || resolve(true)), Some(other));
    }

    /// A platform sweep has no tenant, and only multi-tenant mode turns it
    /// into the all-tenants setting.
    #[tokio::test]
    async fn platform_scope_has_no_tenant() {
        assert_eq!(platform_scope(async { resolve(true) }).await, None);
        assert!(platform_scope(async { in_platform_scope() }).await);
        assert!(!in_platform_scope());
    }

    /// `tokio::spawn` drops the task-local; `spawn` carries it.
    #[tokio::test]
    async fn spawn_carries_the_tenant_and_tokio_spawn_does_not() {
        let other = TenantId(Uuid::new_v4());
        let carried = scope(other, async {
            spawn(async { resolve(true) }).await.unwrap()
        })
        .await;
        assert_eq!(carried, Some(other));
        let lost = scope(other, async {
            tokio::spawn(async { resolve(true) }).await.unwrap()
        })
        .await;
        assert_eq!(lost, None);
    }
}
