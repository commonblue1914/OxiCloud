//! A tenant's OCR switch: whether its files may be sent to the server's
//! OCR extractor (Apache Tika), when the server has one.
//!
//! **Two keys.** The operator decides whether the server has OCR at all
//! (`OXICLOUD_CONTENT_EXTRACTOR=tika`, reported here as `available`); each
//! tenant's administrators decide whether that tenant's files use it.
//! Neither alone sends anything: [`OcrSettingService::effective`] is true
//! only when both say yes.
//!
//! **Who may call this.** Reading and setting the switch is any
//! administrator of the tenant (`AdminCallerPort::require_admin_caller`,
//! the gate of the tenant's other admin endpoints; the `/api/admin` nest
//! declares the role and scope). [`OcrSettingService::effective`] has no
//! caller: the content-index worker reads it, per tenant, before sending
//! any file to Tika.
//!
//! Turning it off stops new sends within [`CACHE_TTL`] in every process;
//! text already extracted stays in the index until the file changes.
//!
//! Design: `docs/architecture/content-extraction.md`.

use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::application::ports::authorization_ports::{AdminCallerPort, AuthorizationEngine};
use crate::application::ports::ocr_setting_ports::{OcrSettingPort, ocr_default_for_mode};
use crate::common::errors::DomainError;
use crate::common::tenant_context;
use crate::domain::entities::tenant::TenantId;

/// How stale a cached switch may be in a process that did not set it.
pub const CACHE_TTL: Duration = Duration::from_secs(15);

/// What an administrator sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OcrSettingView {
    /// The tenant's own switch (or the mode's default).
    pub enabled: bool,
    /// Whether the server has an OCR extractor at all.
    pub available: bool,
}

pub struct OcrSettingService {
    settings: Arc<dyn OcrSettingPort>,
    available: bool,
    cache: moka::sync::Cache<TenantId, bool>,
}

impl OcrSettingService {
    /// `available`: whether this server runs the Tika extractor
    /// (`ContentSearchConfig::tika_configured`).
    pub fn new(settings: Arc<dyn OcrSettingPort>, available: bool) -> Self {
        Self {
            settings,
            available,
            cache: moka::sync::Cache::builder()
                .max_capacity(10_000)
                .time_to_live(CACHE_TTL)
                .build(),
        }
    }

    /// The tenant's switch, stored or the mode's default.
    async fn switch(&self, tenant: TenantId) -> Result<bool, DomainError> {
        if let Some(hit) = self.cache.get(&tenant) {
            return Ok(hit);
        }
        let enabled = self
            .settings
            .get()
            .await?
            .unwrap_or_else(|| ocr_default_for_mode(tenant_context::is_multi_tenant()));
        self.cache.insert(tenant, enabled);
        Ok(enabled)
    }

    /// Whether the current tenant's files go to OCR now: the server has
    /// it AND the tenant has it on. With no tenant in scope, never.
    pub async fn effective(&self) -> Result<bool, DomainError> {
        if !self.available {
            return Ok(false);
        }
        match tenant_context::current() {
            Some(tenant) => self.switch(tenant).await,
            None => Ok(false),
        }
    }

    /// The caller's tenant's switch, for its administrators.
    pub async fn get_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
    ) -> Result<OcrSettingView, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        let tenant = tenant_context::current().ok_or_else(|| {
            DomainError::internal_error("OcrSetting", "no tenant in scope to read a setting for")
        })?;
        Ok(OcrSettingView {
            enabled: self.switch(tenant).await?,
            available: self.available,
        })
    }

    /// Set the caller's tenant's switch. When the server has OCR and it is
    /// turned on, the content-index worker queues the tenant's existing
    /// files for it on its next pass.
    pub async fn set_with_perms<C: AdminCallerPort, A: AuthorizationEngine>(
        &self,
        caller_id: Uuid,
        users: &C,
        authorization: &A,
        enabled: bool,
    ) -> Result<OcrSettingView, DomainError> {
        users.require_admin_caller(authorization, caller_id).await?;
        let tenant = tenant_context::current().ok_or_else(|| {
            DomainError::internal_error("OcrSetting", "no tenant in scope to set a setting for")
        })?;
        self.settings.set(enabled, caller_id).await?;
        self.cache.invalidate(&tenant);
        tracing::info!(
            target: "audit",
            event = "tenancy.ocr_setting_set",
            caller_id = %caller_id,
            tenant_id = %tenant,
            enabled,
            available = self.available,
            "tenant OCR switch set",
        );
        Ok(OcrSettingView {
            enabled,
            available: self.available,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::ocr_setting_ports::MockOcrSettingPort;

    fn stored(value: Option<bool>, reads: usize, available: bool) -> OcrSettingService {
        let mut port = MockOcrSettingPort::new();
        port.expect_get().times(reads).returning(move || Ok(value));
        OcrSettingService::new(Arc::new(port), available)
    }

    /// Both keys are needed: a tenant that turned OCR on sends nothing to a
    /// server without Tika (the store is not even read), and a server with
    /// Tika sends nothing for a tenant that has it off.
    #[tokio::test]
    async fn both_the_server_and_the_tenant_must_say_yes() {
        let t = TenantId(Uuid::from_u128(1));

        let no_tika = stored(Some(true), 0, false);
        assert!(!tenant_context::scope(t, no_tika.effective()).await.unwrap());

        let tenant_off = stored(Some(false), 1, true);
        assert!(
            !tenant_context::scope(t, tenant_off.effective())
                .await
                .unwrap()
        );

        let both = stored(Some(true), 1, true);
        assert!(tenant_context::scope(t, both.effective()).await.unwrap());
    }

    /// The cache is per tenant: one tenant's answer is never another's
    /// (the mock allows exactly one read per tenant).
    #[tokio::test]
    async fn the_cache_is_keyed_by_tenant() {
        let svc = stored(Some(true), 2, true);
        for n in [1u128, 2, 1, 2] {
            let t = TenantId(Uuid::from_u128(n));
            tenant_context::scope(t, svc.effective()).await.unwrap();
        }
    }
}
