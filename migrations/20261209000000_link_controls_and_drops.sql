-- Link controls and upload-only drops (multi-tenant fork, M2 phase C).
--
-- Three things, all tenant-scoped like every other tenant-owned table
-- (20261206000000_tenants.sql § 8):
--
--   1. a link's PERMISSION: 'read' (view and download, what every link
--      was until now) or 'upload_only' (a drop / file request);
--   2. the limits and counters of a drop, and the record of what arrived
--      through it;
--   3. a per-tenant link policy its administrators set.
--
-- Design: docs/architecture/public-links-and-drops.md.
--
-- Cost (src/AGENTS.md § Migrations): `storage.shares` holds one row per
-- public link (thousands at the 10k-user target, not millions). The new
-- column has a constant default, which PostgreSQL 11+ stores in the
-- catalogue without rewriting the table, and the table has no row trigger
-- that fires on ADD COLUMN. The UNIQUE constraint builds one index over
-- that same small table. Everything else creates empty tables.

-- ── 1. Link permission ─────────────────────────────────────────────────
ALTER TABLE storage.shares
    ADD COLUMN permission text NOT NULL DEFAULT 'read'
        CONSTRAINT shares_permission_check
        CHECK (permission IN ('read', 'upload_only'));

COMMENT ON COLUMN storage.shares.permission IS
    'read = view and download through a Viewer token grant (the only kind '
    'before M2 phase C). upload_only = a drop: no grant at all, so the '
    'visitor can list, read and download nothing; limits in storage.share_drops.';

-- Parent key for the composite foreign key below (the tenants migration
-- adds one only to tables that were already referenced).
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conname = 'shares_id_tenant_key'
                      AND conrelid = 'storage.shares'::regclass) THEN
        ALTER TABLE storage.shares
            ADD CONSTRAINT shares_id_tenant_key UNIQUE (id, tenant_id);
    END IF;
END
$$;

-- ── 2. Drops ───────────────────────────────────────────────────────────
--
-- One row per upload-only link. A read link has no row here.
--
-- `expires_at` lives here because a read link's expiry lives on its
-- token grant (storage.role_grants.expires_at) and a drop has no grant.
--
-- The counters are the reservation, not a cache: an upload takes its
-- slot with one conditional UPDATE (share_drop_pg_repository.rs), so two
-- concurrent visitors cannot both take the last one. They count what was
-- accepted through the link and never go down when the owner later
-- moves or deletes a received file: the caps bound what a link may bring
-- in, not what the folder holds.
CREATE TABLE storage.share_drops (
    share_id        uuid        NOT NULL PRIMARY KEY,
    tenant_id       uuid        NOT NULL DEFAULT auth.current_tenant_id()
                    REFERENCES auth.tenants(id),
    expires_at      timestamptz,
    -- Largest single file the link accepts. Always set.
    max_file_bytes  bigint      NOT NULL CHECK (max_file_bytes > 0),
    -- NULL = no cap of its own (the drive, user and tenant quotas still apply).
    max_total_bytes bigint      CHECK (max_total_bytes IS NULL OR max_total_bytes > 0),
    max_files       integer     CHECK (max_files IS NULL OR max_files > 0),
    bytes_received  bigint      NOT NULL DEFAULT 0 CHECK (bytes_received >= 0),
    files_received  integer     NOT NULL DEFAULT 0 CHECK (files_received >= 0),
    CONSTRAINT share_drops_share_fkey
        FOREIGN KEY (share_id, tenant_id)
        REFERENCES storage.shares (id, tenant_id) ON DELETE CASCADE
);

COMMENT ON TABLE storage.share_drops IS
    'Limits and counters of an upload-only public link (a drop). '
    'See docs/architecture/public-links-and-drops.md.';

ALTER TABLE storage.share_drops ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.share_drops
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());

-- Provenance: which link a file arrived through. Kept for as long as the
-- file exists (it goes with the file), and deliberately NOT tied to the
-- link by a foreign key: revoking the link must not erase the record of
-- what came in through it. `share_id` is therefore a record, not a
-- relationship, like `owner_departure_grants.grant_id`.
CREATE TABLE storage.share_drop_uploads (
    id          uuid        NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id   uuid        NOT NULL DEFAULT auth.current_tenant_id()
                REFERENCES auth.tenants(id),
    share_id    uuid        NOT NULL,
    file_id     uuid        NOT NULL,
    size_bytes  bigint      NOT NULL CHECK (size_bytes >= 0),
    received_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT share_drop_uploads_file_fkey
        FOREIGN KEY (file_id, tenant_id)
        REFERENCES storage.files (id, tenant_id) ON DELETE CASCADE,
    CONSTRAINT share_drop_uploads_file_once UNIQUE (file_id)
);

CREATE INDEX idx_share_drop_uploads_share
    ON storage.share_drop_uploads (share_id, received_at);

COMMENT ON TABLE storage.share_drop_uploads IS
    'Which upload-only link each anonymously uploaded file arrived through.';

ALTER TABLE storage.share_drop_uploads ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.share_drop_uploads
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());

-- ── 3. Tenant link policy ──────────────────────────────────────────────
--
-- No row = the mode's default (application::ports::link_policy_ports):
-- everything allowed on a single-tenant install, exactly as before;
-- links and drops OFF in multi-tenant mode until the tenant's
-- administrator enables them.
CREATE TABLE storage.tenant_link_policies (
    tenant_id        uuid        NOT NULL DEFAULT auth.current_tenant_id()
                     PRIMARY KEY REFERENCES auth.tenants(id),
    links_enabled    boolean     NOT NULL,
    drops_enabled    boolean     NOT NULL,
    require_password boolean     NOT NULL DEFAULT false,
    -- NULL = no cap. Otherwise a link must expire within this many days.
    max_expiry_days  integer     CHECK (max_expiry_days IS NULL OR max_expiry_days > 0),
    -- The administrator who last set it. A record, not a relationship.
    updated_by       uuid,
    updated_at       timestamptz NOT NULL DEFAULT now()
);

COMMENT ON TABLE storage.tenant_link_policies IS
    'Public-link policy a tenant''s administrators set '
    '(PUT /api/admin/tenant/link-policy). No row = the default for the mode.';

ALTER TABLE storage.tenant_link_policies ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.tenant_link_policies
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());
