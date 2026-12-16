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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::domain::entities::tenant::{DEFAULT_TENANT_ID, TenantId};

tokio::task_local! {
    static CURRENT_TENANT: TenantId;
    static PLATFORM_SCOPE: ();
    static REQUEST_AUTHORITY: Arc<str>;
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

/// The `tid` claim for a credential minted now: the current tenant, with
/// the default tenant written as "absent" so credentials issued before
/// multi-tenancy, and every credential of a single-tenant server, keep
/// their meaning. `Err` when there is no tenant to mint for (multi-tenant
/// mode outside a scope): the caller must refuse rather than issue a
/// credential that would read as the default tenant's.
///
/// One rule for every signed credential the server issues (access token,
/// share ring, share-unlock cookie), paired with [`tenant_of_claim`] and
/// [`admits`] on the way back in.
pub fn claim_for_minting() -> Result<Option<String>, NoTenantToMintFor> {
    match current() {
        Some(t) if t.is_default() => Ok(None),
        Some(t) => Ok(Some(t.to_string())),
        None => Err(NoTenantToMintFor),
    }
}

/// See [`claim_for_minting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoTenantToMintFor;

/// The tenant a credential's `tid` claim names. Absent is the default
/// tenant. A present-but-unparseable claim must not read as the default
/// tenant: it maps to the nil tenant, which no request runs for.
pub fn tenant_of_claim(tid: Option<&str>) -> TenantId {
    match tid {
        None => DEFAULT_TENANT_ID,
        Some(t) => TenantId(uuid::Uuid::parse_str(t).unwrap_or_else(|_| uuid::Uuid::nil())),
    }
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

/// [`scope`] for an HTTP request: also remembers the `host[:port]` the
/// tenant was resolved from, for [`base_url_here`]. Only the tenant layer
/// calls it; the authority is one of the tenant's registered hostnames by
/// construction.
pub async fn request_scope<F: Future>(tenant: TenantId, authority: &str, fut: F) -> F::Output {
    REQUEST_AUTHORITY
        .scope(Arc::from(authority), scope(tenant, fut))
        .await
}

/// The `host[:port]` the current request was routed to its tenant by.
/// `None` outside a request, and always in single-tenant mode, where the
/// tenant layer is not installed.
pub fn request_authority() -> Option<Arc<str>> {
    REQUEST_AUTHORITY.try_with(Arc::clone).ok()
}

/// The public base URL to hand to a client of the current request.
///
/// `instance` is `AppConfig::base_url()`. A multi-tenant server has no one
/// base URL: a client that pairs on tenant A's hostname must be sent back
/// to that hostname, so the scheme and path are kept and the authority is
/// the request's own. Single-tenant, and outside a request: `instance`
/// unchanged.
pub fn base_url_here(instance: &str) -> String {
    match request_authority() {
        Some(authority) if is_multi_tenant() => rebase_url(instance, &authority),
        _ => instance.to_string(),
    }
}

fn rebase_url(instance: &str, authority: &str) -> String {
    let (scheme, rest) = instance.split_once("://").unwrap_or(("http", instance));
    let path = rest.find('/').map_or("", |at| &rest[at..]);
    format!("{scheme}://{authority}{path}")
}

/// Audit an id that the current tenant does not have, saying whether
/// ANOTHER tenant has it.
///
/// `owner` is the one deliberate cross-tenant read: it runs detached, in a
/// platform scope, after the caller has decided its answer, so it can
/// change neither the response nor its timing, and all it returns is a
/// tenant id for the log. `emit` writes the audit line. Single-tenant mode
/// skips the lookup: there is no other tenant to name.
pub fn audit_unseen<F, E>(owner: F, emit: E)
where
    F: Future<Output = Result<Option<uuid::Uuid>, crate::common::errors::DomainError>>
        + Send
        + 'static,
    E: FnOnce(Option<TenantId>) + Send + 'static,
{
    if !is_multi_tenant() {
        emit(None);
        return;
    }
    // Plain `tokio::spawn`, NOT [`spawn`]: the task must leave the
    // request's tenant scope for the platform scope to apply.
    tokio::spawn(platform_scope(async move {
        let owner = owner.await.unwrap_or_else(|e| {
            tracing::warn!("could not look up the tenant of a refused id: {e}");
            None
        });
        emit(owner.map(TenantId));
    }));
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

    /// The claim round trip every signed credential shares: the default
    /// tenant is written as absent, and garbage never reads as it.
    #[tokio::test]
    async fn tenant_claims_round_trip_and_garbage_is_no_tenant() {
        let other = TenantId(Uuid::new_v4());
        let claim = scope(other, async { claim_for_minting() }).await.unwrap();
        assert_eq!(claim.as_deref(), Some(other.to_string().as_str()));
        assert_eq!(tenant_of_claim(claim.as_deref()), other);
        let default_claim = scope(DEFAULT_TENANT_ID, async { claim_for_minting() })
            .await
            .unwrap();
        assert_eq!(default_claim, None);
        assert_eq!(tenant_of_claim(None), DEFAULT_TENANT_ID);
        assert_eq!(tenant_of_claim(Some("not-a-uuid")), TenantId(Uuid::nil()));
        assert_ne!(tenant_of_claim(Some("not-a-uuid")), DEFAULT_TENANT_ID);
    }

    /// A platform sweep has no tenant, and only multi-tenant mode turns it
    /// into the all-tenants setting.
    #[tokio::test]
    async fn platform_scope_has_no_tenant() {
        assert_eq!(platform_scope(async { resolve(true) }).await, None);
        assert!(platform_scope(async { in_platform_scope() }).await);
        assert!(!in_platform_scope());
    }

    /// A client that pairs on a tenant's hostname must be told that
    /// hostname: the instance's own base URL would send tenant A's client
    /// to whichever tenant the operator's URL resolves to.
    #[tokio::test]
    async fn a_base_url_is_rebuilt_on_the_requests_authority() {
        assert_eq!(
            rebase_url("https://cloud.example.com/oxi", "a.example.com"),
            "https://a.example.com/oxi"
        );
        assert_eq!(
            rebase_url("http://127.0.0.1:8086", "a.test:8193"),
            "http://a.test:8193"
        );
        assert_eq!(request_authority(), None);
        let seen = request_scope(DEFAULT_TENANT_ID, "a.test:8193", async {
            (request_authority(), resolve(true))
        })
        .await;
        assert_eq!(seen.0.as_deref(), Some("a.test:8193"));
        assert_eq!(seen.1, Some(DEFAULT_TENANT_ID));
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
