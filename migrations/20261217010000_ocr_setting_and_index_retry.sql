-- M3 phase B: OCR through an Apache Tika server.
-- Design: docs/architecture/content-extraction.md.
--
-- ── 1. A tenant's OCR switch ──────────────────────────────────────────
--
-- Whether this tenant's files may be sent to the server's Tika
-- (`OXICLOUD_CONTENT_EXTRACTOR=tika`). `enabled` NULL = the mode's
-- default (application::ports::ocr_setting_ports): on for a single-tenant
-- install, as OpenCloud's `SEARCH_EXTRACTOR_TYPE=tika` is server-wide;
-- off in multi-tenant mode until the tenant's administrator turns it on
-- (PUT /api/admin/tenant/ocr).
--
-- `backfill_queued_at`: when the content-index worker last queued this
-- tenant's existing files for OCR. NULL = due (OCR just turned on, or
-- the server ran without Tika since). The worker sets it; turning OCR
-- off clears it, so turning it on again re-queues what arrived between.
CREATE TABLE storage.tenant_ocr_settings (
    tenant_id          uuid        NOT NULL DEFAULT auth.current_tenant_id()
                       PRIMARY KEY REFERENCES auth.tenants(id),
    enabled            boolean,
    backfill_queued_at timestamptz,
    -- The administrator who last set `enabled`. A record, not a relationship.
    updated_by         uuid,
    updated_at         timestamptz NOT NULL DEFAULT now()
);

COMMENT ON TABLE storage.tenant_ocr_settings IS
    'Whether a tenant''s files go to the server''s OCR extractor (Tika). '
    'No row or enabled NULL = the default for the mode.';

ALTER TABLE storage.tenant_ocr_settings ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.tenant_ocr_settings
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());

-- ── 2. Retry later on the content-index queue ─────────────────────────
--
-- A file whose OCR could not run because Tika was down (or because the
-- batch's OCR budget was spent) is queued again with `not_before` in the
-- future instead of being recorded as "no text". `attempts` drives the
-- backoff (5 s doubling, capped at one hour, as OpenCloud's
-- postprocessing retry; no attempt limit, since an outage is not the
-- file's fault). NULL = due now / never retried.
--
-- Cost: both columns are nullable with no default, so this is a
-- metadata-only change; the queue is a transient table anyway. No index:
-- the drain already walks (tenant_id, id) and the filter is applied to
-- that small range.
ALTER TABLE storage.search_index_dirty
    ADD COLUMN not_before timestamptz,
    ADD COLUMN attempts   integer;
