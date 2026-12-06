//! Port for the tenant directory: which tenants exist, which hostnames
//! address them, and their lifecycle state.
//!
//! The directory is platform data. Its tables (`auth.tenants`,
//! `auth.tenant_hostnames`) carry no tenant of their own and no row-level
//! security, so an implementation can read them from any task. Who may
//! CHANGE them is decided by `TenantAdminService`, never by a caller of
//! this port. See `docs/architecture/multi-tenancy.md`.

use async_trait::async_trait;

use crate::common::errors::DomainError;
use crate::domain::entities::tenant::{Tenant, TenantId, TenantState};

/// A tenant with the hostnames that address it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantRecord {
    pub tenant: Tenant,
    pub hostnames: Vec<String>,
}

#[async_trait]
pub trait TenantDirectoryPort: Send + Sync + 'static {
    /// The tenant a request for `hostname` belongs to. `hostname` must
    /// already be normalised (see [`normalize_hostname`]). `Ok(None)` for
    /// a hostname no tenant registered.
    async fn resolve_hostname(&self, hostname: &str) -> Result<Option<Tenant>, DomainError>;

    async fn list(&self) -> Result<Vec<TenantRecord>, DomainError>;

    async fn get(&self, id: TenantId) -> Result<Option<TenantRecord>, DomainError>;

    /// Create a tenant with its hostnames, atomically. Fails with
    /// `AlreadyExists` when the slug or any hostname is taken.
    async fn create(
        &self,
        slug: &str,
        display_name: &str,
        hostnames: &[String],
    ) -> Result<TenantRecord, DomainError>;

    async fn set_state(&self, id: TenantId, state: TenantState) -> Result<(), DomainError>;
}

/// Lower-case a Host value and strip the port and any trailing dot, so
/// `Files.Example.COM.:8443` and `files.example.com` name one tenant.
/// Returns `None` for an empty or syntactically impossible hostname.
pub fn normalize_hostname(raw: &str) -> Option<String> {
    let raw = raw.trim();
    // `[v6]:port` keeps its brackets; `host:port` loses the port.
    let host = if let Some(rest) = raw.strip_prefix('[') {
        let end = rest.find(']')?;
        &raw[..end + 2]
    } else {
        raw.rsplit_once(':').map_or(raw, |(h, port)| {
            if port.chars().all(|c| c.is_ascii_digit()) {
                h
            } else {
                raw
            }
        })
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '[' | ']' | ':'));
    valid.then_some(host)
}

/// A tenant slug: 2-63 characters of `[a-z0-9-]`, not starting or ending
/// with `-`.
pub fn is_valid_slug(slug: &str) -> bool {
    (2..=63).contains(&slug.len())
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostnames_normalise_case_port_and_trailing_dot() {
        assert_eq!(
            normalize_hostname("Files.Example.COM.:8443").as_deref(),
            Some("files.example.com")
        );
        assert_eq!(normalize_hostname("a.test").as_deref(), Some("a.test"));
        assert_eq!(normalize_hostname("[::1]:8086").as_deref(), Some("[::1]"));
        assert_eq!(normalize_hostname(""), None);
        assert_eq!(normalize_hostname("bad host"), None);
        assert_eq!(normalize_hostname("evil/host"), None);
    }

    #[test]
    fn slugs_are_restricted() {
        assert!(is_valid_slug("acme"));
        assert!(is_valid_slug("acme-2"));
        assert!(!is_valid_slug("a"));
        assert!(!is_valid_slug("-acme"));
        assert!(!is_valid_slug("Acme"));
        assert!(!is_valid_slug("acme_co"));
    }
}
