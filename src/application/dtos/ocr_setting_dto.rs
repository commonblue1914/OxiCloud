//! DTOs for a tenant's OCR switch: `GET/PUT /api/admin/tenant/ocr`.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::application::services::ocr_setting_service::OcrSettingView;

/// Whether this organization's files go to the server's OCR extractor.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct OcrSettingDto {
    /// The organization's own switch. Off by default on a multi-tenant
    /// server, on by default on a single-tenant one.
    pub enabled: bool,
    /// Whether the server has an OCR extractor (`OXICLOUD_CONTENT_EXTRACTOR=tika`).
    /// Without one, `enabled` is kept but nothing is sent anywhere.
    pub available: bool,
}

impl From<OcrSettingView> for OcrSettingDto {
    fn from(v: OcrSettingView) -> Self {
        Self {
            enabled: v.enabled,
            available: v.available,
        }
    }
}

/// Turn OCR on or off for the caller's organization.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SetOcrSettingDto {
    pub enabled: bool,
}
