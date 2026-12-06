-- Per-tenant storage quota (multi-tenant fork, M2 phase B).
--
-- A tenant may be given a storage quota. It counts everything the
-- tenant stores: current file content (trashed included, as drive and
-- user quotas do) plus file versions. Like the drive and personal-user
-- quotas (docs/architecture/file-versions.md § Quota), version history
-- only ever occupies free space: the upload gate counts CURRENT content
-- only, and once a write lands, the oldest versions in the tenant are
-- pruned until the tenant fits again. A save is never refused because
-- of history alone, and pruning never deletes a file.
--
-- Design: docs/architecture/storage-quotas.md § Tenant quota.
-- Plan and phase order: docs/plan/multi-tenant-m2.md.

ALTER TABLE auth.tenants
    ADD COLUMN storage_quota_bytes bigint
        CONSTRAINT tenants_storage_quota_positive
        CHECK (storage_quota_bytes IS NULL OR storage_quota_bytes > 0);

COMMENT ON COLUMN auth.tenants.storage_quota_bytes IS
    'Bytes the tenant may store: files plus versions. NULL = unlimited. '
    'Set by the platform operator (PUT /api/platform/tenants/{id}/quota).';

-- ── The tenant's running counters ──────────────────────────────────────
--
-- A row exists ONLY while the tenant has a quota: it is created when a
-- quota is set and deleted when the quota is lifted. Every trigger below
-- adjusts the row with an UPDATE, which matches nothing — and so takes
-- no lock and costs one index probe — for a tenant without a row. A
-- single-tenant install, or any tenant without a quota, pays nothing
-- per write.
--
-- `used_bytes` mirrors SUM(storage.drives.used_bytes) of the tenant,
-- which already counts files and versions (storage.drive_stored_bytes).
-- `version_bytes` is SUM(storage.file_versions.size). The gate reads
-- `used_bytes - version_bytes` (current content); pruning reads
-- `used_bytes`. Both are a cache, like the drive and user counters: the
-- `usage_reconcile` job recomputes them from the drives and versions of
-- the tenant, so a lost adjustment is a bounded drift, never data loss.
CREATE TABLE storage.tenant_usage (
    tenant_id     uuid        NOT NULL DEFAULT auth.current_tenant_id()
                  PRIMARY KEY REFERENCES auth.tenants(id),
    used_bytes    bigint      NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    version_bytes bigint      NOT NULL DEFAULT 0 CHECK (version_bytes >= 0),
    updated_at    timestamptz NOT NULL DEFAULT now()
);

COMMENT ON TABLE storage.tenant_usage IS
    'Cached storage counters of a tenant WITH a quota (no row = no quota). '
    'Kept by statement triggers on storage.drives and storage.file_versions; '
    'recomputed by usage_reconcile.';

ALTER TABLE storage.tenant_usage ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.tenant_usage
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());

-- Statement-level, with transition tables, rather than per row: a
-- statement that changes many drives (the reconcile sweep, a pruning
-- pass) adjusts the tenant row ONCE, at the end of the statement. That
-- keeps the tenant row the LAST lock a usage write takes (after its
-- drive rows), which is the order every writer follows; see
-- `storage.tenant_quota_prune` below.
CREATE FUNCTION storage.tenant_usage_on_drives() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- Cheapest possible exit for tenants without a quota.
    IF NOT EXISTS (SELECT 1 FROM storage.tenant_usage) THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'INSERT' THEN
        UPDATE storage.tenant_usage tu
           SET used_bytes = GREATEST(0, tu.used_bytes + d.delta), updated_at = now()
          FROM (SELECT tenant_id, SUM(used_bytes)::bigint AS delta
                  FROM tenant_usage_new GROUP BY tenant_id) d
         WHERE tu.tenant_id = d.tenant_id AND d.delta <> 0;
    ELSIF TG_OP = 'DELETE' THEN
        UPDATE storage.tenant_usage tu
           SET used_bytes = GREATEST(0, tu.used_bytes - d.delta), updated_at = now()
          FROM (SELECT tenant_id, SUM(used_bytes)::bigint AS delta
                  FROM tenant_usage_old GROUP BY tenant_id) d
         WHERE tu.tenant_id = d.tenant_id AND d.delta <> 0;
    ELSE
        UPDATE storage.tenant_usage tu
           SET used_bytes = GREATEST(0, tu.used_bytes + d.delta), updated_at = now()
          FROM (SELECT tenant_id, SUM(delta)::bigint AS delta
                  FROM (SELECT tenant_id, used_bytes AS delta FROM tenant_usage_new
                        UNION ALL
                        SELECT tenant_id, -used_bytes FROM tenant_usage_old) x
                 GROUP BY tenant_id) d
         WHERE tu.tenant_id = d.tenant_id AND d.delta <> 0;
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_drives_tenant_usage_ins
    AFTER INSERT ON storage.drives
    REFERENCING NEW TABLE AS tenant_usage_new
    FOR EACH STATEMENT EXECUTE FUNCTION storage.tenant_usage_on_drives();
CREATE TRIGGER trg_drives_tenant_usage_del
    AFTER DELETE ON storage.drives
    REFERENCING OLD TABLE AS tenant_usage_old
    FOR EACH STATEMENT EXECUTE FUNCTION storage.tenant_usage_on_drives();
CREATE TRIGGER trg_drives_tenant_usage_upd
    AFTER UPDATE ON storage.drives
    REFERENCING OLD TABLE AS tenant_usage_old NEW TABLE AS tenant_usage_new
    FOR EACH STATEMENT EXECUTE FUNCTION storage.tenant_usage_on_drives();

CREATE FUNCTION storage.tenant_usage_on_versions() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM storage.tenant_usage) THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'INSERT' THEN
        UPDATE storage.tenant_usage tu
           SET version_bytes = GREATEST(0, tu.version_bytes + d.delta), updated_at = now()
          FROM (SELECT tenant_id, SUM(size)::bigint AS delta
                  FROM tenant_usage_new GROUP BY tenant_id) d
         WHERE tu.tenant_id = d.tenant_id AND d.delta <> 0;
    ELSE
        UPDATE storage.tenant_usage tu
           SET version_bytes = GREATEST(0, tu.version_bytes - d.delta), updated_at = now()
          FROM (SELECT tenant_id, SUM(size)::bigint AS delta
                  FROM tenant_usage_old GROUP BY tenant_id) d
         WHERE tu.tenant_id = d.tenant_id AND d.delta <> 0;
    END IF;
    RETURN NULL;
END;
$$;

CREATE TRIGGER trg_file_versions_tenant_usage_ins
    AFTER INSERT ON storage.file_versions
    REFERENCING NEW TABLE AS tenant_usage_new
    FOR EACH STATEMENT EXECUTE FUNCTION storage.tenant_usage_on_versions();
CREATE TRIGGER trg_file_versions_tenant_usage_del
    AFTER DELETE ON storage.file_versions
    REFERENCING OLD TABLE AS tenant_usage_old
    FOR EACH STATEMENT EXECUTE FUNCTION storage.tenant_usage_on_versions();

-- Oldest-first walk over one tenant's versions, for pruning and for the
-- reconcile SUM. `idx_file_versions_superseded_at` (phase A) serves the
-- age sweep, which spans every tenant; this one stops at the tenant.
CREATE INDEX idx_file_versions_tenant_superseded
    ON storage.file_versions (tenant_id, superseded_at, id);

-- ── Pruning a tenant back under its quota ──────────────────────────────
--
-- If the tenant stores more than its quota, delete its OLDEST versions,
-- across all of its drives, until it fits — or until it has no versions
-- left (current content alone can exceed the quota only by the bounded
-- slack of the upload gate, or because the operator lowered the quota;
-- neither is fixed by deleting files, so this never tries). Returns the
-- bytes pruned.
--
-- Called after a write that may have pushed the tenant over (an upload's
-- usage delta, a version settle), by the hourly `file_versions_retention`
-- job, and when the operator sets a quota.
--
-- Lock order, the reason for the shape below: version rows (FOR UPDATE,
-- so a concurrent retention pass cannot delete the same rows and charge
-- the counters twice), then drive rows, then — through the drives'
-- statement trigger — the tenant row, then user rows. Every usage delta
-- takes a drive row then the tenant row, so this order cannot form a
-- cycle with them. Two prunes of one tenant are serialised by an
-- advisory lock rather than left to race over the same oldest rows.
--
-- SECURITY INVOKER: row-level security confines it to the caller's
-- tenant like any other statement.
CREATE FUNCTION storage.tenant_quota_prune(p_tenant_id uuid)
RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE
    v_used   bigint;
    v_quota  bigint;
    v_over   bigint;
    v_acc    bigint := 0;
    v_ids    uuid[] := '{}';
    r        record;
BEGIN
    SELECT tu.used_bytes, t.storage_quota_bytes
      INTO v_used, v_quota
      FROM storage.tenant_usage tu
      JOIN auth.tenants t ON t.id = tu.tenant_id
     WHERE tu.tenant_id = p_tenant_id;
    IF NOT FOUND OR v_quota IS NULL OR v_used <= v_quota THEN
        RETURN 0;
    END IF;

    PERFORM pg_advisory_xact_lock(hashtext('storage.tenant_quota_prune'),
                                  hashtext(p_tenant_id::text));
    -- Re-read under the lock: a prune that held it may have fixed it.
    SELECT tu.used_bytes INTO v_used
      FROM storage.tenant_usage tu WHERE tu.tenant_id = p_tenant_id;
    IF v_used <= v_quota THEN
        RETURN 0;
    END IF;
    v_over := v_used - v_quota;

    FOR r IN
        SELECT v.id, v.size
          FROM storage.file_versions v
         WHERE v.tenant_id = p_tenant_id
         ORDER BY v.superseded_at, v.id
           FOR UPDATE
    LOOP
        EXIT WHEN v_acc >= v_over;
        v_ids := v_ids || r.id;
        v_acc := v_acc + r.size;
    END LOOP;
    IF cardinality(v_ids) = 0 THEN
        RETURN 0;
    END IF;

    -- Drives first (the bytes leave the drive that stores them) ...
    UPDATE storage.drives d
       SET used_bytes = GREATEST(0, d.used_bytes - g.bytes)
      FROM (SELECT f.drive_id, SUM(v.size)::bigint AS bytes
              FROM storage.file_versions v
              JOIN storage.files f ON f.id = v.file_id AND f.tenant_id = v.tenant_id
             WHERE v.id = ANY(v_ids)
             GROUP BY f.drive_id) g
     WHERE d.id = g.drive_id;

    -- ... then the envelope of each personal drive's owner ...
    UPDATE auth.users u
       SET storage_used_bytes = GREATEST(0, u.storage_used_bytes - o.bytes)
      FROM (SELECT gr.subject_id AS user_id, SUM(v.size)::bigint AS bytes
              FROM storage.file_versions v
              JOIN storage.files f ON f.id = v.file_id AND f.tenant_id = v.tenant_id
              JOIN storage.drives d ON d.id = f.drive_id AND d.kind = 'personal'
              JOIN storage.role_grants gr
                ON gr.resource_type = 'drive' AND gr.resource_id = d.id
               AND gr.role = 'owner' AND gr.subject_type = 'user'
             WHERE v.id = ANY(v_ids)
             GROUP BY gr.subject_id) o
     WHERE u.id = o.user_id;

    -- ... then the versions themselves. Each row's delete releases its
    -- blob reference (trg_file_versions_decrement_blob_ref).
    DELETE FROM storage.file_versions v WHERE v.id = ANY(v_ids);

    RETURN v_acc;
END;
$$;

COMMENT ON FUNCTION storage.tenant_quota_prune(uuid) IS
    'Delete the oldest versions of a tenant while it stores more than its '
    'quota. Returns bytes pruned. Never deletes a file.';

-- ── Recomputing the counters ───────────────────────────────────────────
--
-- What `usage_reconcile` runs for each tenant, after its drive sweep:
-- the counters as the drives and versions say they are. No row (no
-- quota) = nothing to do.
CREATE FUNCTION storage.tenant_usage_recompute(p_tenant_id uuid)
RETURNS boolean
LANGUAGE sql AS $$
    UPDATE storage.tenant_usage tu
       SET used_bytes = s.used, version_bytes = s.versions, updated_at = now()
      FROM (SELECT (SELECT COALESCE(SUM(d.used_bytes), 0)::bigint
                      FROM storage.drives d WHERE d.tenant_id = p_tenant_id) AS used,
                   (SELECT COALESCE(SUM(v.size), 0)::bigint
                      FROM storage.file_versions v WHERE v.tenant_id = p_tenant_id) AS versions) s
     WHERE tu.tenant_id = p_tenant_id
       AND (tu.used_bytes, tu.version_bytes) IS DISTINCT FROM (s.used, s.versions)
    RETURNING true
$$;
