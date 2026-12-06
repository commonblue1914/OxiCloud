-- File versions (multi-tenant fork, M2 phase A).
--
-- Every content change of a file keeps the bytes it replaced as an
-- immutable version row. The row TAKES OVER the blob reference the file
-- row used to hold, so no byte is copied and no reference is ever
-- released and re-taken: the swap in
-- `FileBlobWriteRepository::swap_blob_hash` moves it from the file to
-- the version in one statement.
--
-- Design and behaviour: docs/architecture/file-versions.md.
-- Plan and phase order: docs/plan/multi-tenant-m2.md.

CREATE TABLE storage.file_versions (
    id                   uuid        NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id            uuid        NOT NULL DEFAULT auth.current_tenant_id()
                         REFERENCES auth.tenants(id),
    file_id              uuid        NOT NULL,
    -- The content this version is. Holds ONE reference on the manifest
    -- (or legacy blob) it names, exactly like `storage.files.blob_hash`,
    -- and gives it back through `storage.decrement_blob_ref()` below.
    blob_hash            varchar(64) NOT NULL,
    size                 bigint      NOT NULL CHECK (size >= 0),
    mime_type            text        NOT NULL,
    -- The content clock and principal of the bytes when they were
    -- current — copied from the file row, so a restored version and the
    -- history list both say who wrote these bytes and when.
    content_modified_at  timestamptz NOT NULL,
    -- A record of who, not a relationship: no foreign key, so deleting
    -- a user does not rewrite history (the same id can be shown as
    -- "deleted user"). Always a user of this row's tenant, because only
    -- the tenant's own write path inserts here.
    content_modified_by  uuid,
    -- When these bytes stopped being current, and by whose write.
    -- Server clock only: retention is computed from this column and must
    -- not be client-assertable (an X-OC-Mtime cannot age a version out).
    superseded_at        timestamptz NOT NULL DEFAULT now(),
    superseded_by        uuid,
    -- Composite: a version can only ever belong to a file of its own
    -- tenant (a cross-tenant reference is 23503, not a policy question).
    -- CASCADE: a file's history goes with the file on permanent delete,
    -- and the per-row trigger below releases each version's reference.
    CONSTRAINT file_versions_file_id_fkey FOREIGN KEY (file_id, tenant_id)
        REFERENCES storage.files (id, tenant_id) ON DELETE CASCADE
);

-- History listing and per-file count cap: newest first for one file.
CREATE INDEX idx_file_versions_file
    ON storage.file_versions (file_id, superseded_at DESC, id DESC);
-- Age-based retention sweep.
CREATE INDEX idx_file_versions_superseded_at
    ON storage.file_versions (superseded_at);
-- Reference-registry lookups (GC reap predicate, consistency recompute).
CREATE INDEX idx_file_versions_blob_hash
    ON storage.file_versions (blob_hash);

-- Release the version's blob reference when the row goes — by explicit
-- delete, retention, quota pruning, or cascade from the file. The same
-- tenant-qualified, manifest-first function `storage.files` uses.
CREATE TRIGGER trg_file_versions_decrement_blob_ref
    AFTER DELETE ON storage.file_versions
    FOR EACH ROW EXECUTE FUNCTION storage.decrement_blob_ref();

-- Row-level security, identical to every other tenant-owned table
-- (20261206000000_tenants.sql § 8).
ALTER TABLE storage.file_versions ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.file_versions
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());

-- ── Stored bytes per drive ─────────────────────────────────────────────
--
-- THE definition of what a drive's `used_bytes` counts: every file row
-- (trashed included, as before) plus every version of those files.
-- The reconciliation sweep and `drives_consistency` both read it, so
-- they cannot disagree about what "honest" means.
--
-- A version is charged to the drive its file is in NOW (it travels with
-- a moved file).
CREATE VIEW storage.drive_stored_bytes AS
SELECT drive_id, SUM(size)::bigint AS total
  FROM (
        SELECT f.drive_id, f.size
          FROM storage.files f
        UNION ALL
        SELECT f.drive_id, v.size
          FROM storage.file_versions v
          JOIN storage.files f
            ON f.id = v.file_id AND f.tenant_id = v.tenant_id
       ) s
 GROUP BY drive_id;

-- A view runs with its owner's rights unless told otherwise; the owner
-- is not bound by row-level security. Same treatment as
-- storage.trash_items in the tenants migration (PG 15+; multi-tenant
-- mode refuses older servers).
DO $$
BEGIN
    IF current_setting('server_version_num')::int >= 150000 THEN
        EXECUTE 'ALTER VIEW storage.drive_stored_bytes SET (security_invoker = true)';
    END IF;
END
$$;

-- ── Settling a version-bytes change on the counters ────────────────────
--
-- Applies `p_delta` bytes of version history to the drive's cached
-- `used_bytes` (and to the owner's envelope when the drive is personal),
-- then, if either cap is now exceeded, prunes the OLDEST versions until
-- it is not — Nextcloud's rule, chosen by the project owner on
-- 2026-12-06: history only ever occupies free space, and a save is never
-- refused because of history alone.
--
-- Returns the number of bytes pruned. Counters are a cache: the
-- `usage_reconcile` sweep recomputes them from `drive_stored_bytes`, so a
-- lost settle is a bounded, self-healing drift, never data loss. Pruning
-- reads the counters, so it can only ever delete versions — never a file.
--
-- SECURITY INVOKER (the default): row-level security confines it to the
-- caller's tenant like any other statement.
CREATE FUNCTION storage.file_versions_settle(p_drive_id uuid, p_delta bigint)
RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE
    v_kind        text;
    v_used        bigint;
    v_quota       bigint;
    v_owner       uuid;
    v_user_used   bigint;
    v_user_quota  bigint;
    v_over        bigint;
    v_pruned      bigint := 0;
    v_step        bigint;
BEGIN
    UPDATE storage.drives
       SET used_bytes = GREATEST(0, used_bytes + p_delta)
     WHERE id = p_drive_id
    RETURNING kind, used_bytes, quota_bytes INTO v_kind, v_used, v_quota;
    IF NOT FOUND THEN
        RETURN 0;
    END IF;

    IF v_kind = 'personal' THEN
        SELECT g.subject_id INTO v_owner
          FROM storage.role_grants g
         WHERE g.resource_type = 'drive' AND g.resource_id = p_drive_id
           AND g.role = 'owner' AND g.subject_type = 'user'
         LIMIT 1;
        IF v_owner IS NOT NULL THEN
            UPDATE auth.users
               SET storage_used_bytes = GREATEST(0, storage_used_bytes + p_delta)
             WHERE id = v_owner
            RETURNING storage_used_bytes, storage_quota_bytes INTO v_user_used, v_user_quota;
        END IF;
    END IF;

    -- Drive cap (NULL = unlimited).
    IF v_quota IS NOT NULL AND v_used > v_quota THEN
        v_over := v_used - v_quota;
        WITH cand AS (
            SELECT v.id, v.size,
                   SUM(v.size) OVER (ORDER BY v.superseded_at, v.id) AS cum
              FROM storage.file_versions v
              JOIN storage.files f ON f.id = v.file_id AND f.tenant_id = v.tenant_id
             WHERE f.drive_id = p_drive_id
        ), gone AS (
            DELETE FROM storage.file_versions v
             USING cand
             WHERE v.id = cand.id AND cand.cum - cand.size < v_over
            RETURNING v.size
        )
        SELECT COALESCE(SUM(size), 0) INTO v_step FROM gone;
        v_pruned := v_pruned + v_step;
        IF v_step > 0 THEN
            UPDATE storage.drives SET used_bytes = GREATEST(0, used_bytes - v_step)
             WHERE id = p_drive_id;
            IF v_owner IS NOT NULL THEN
                UPDATE auth.users SET storage_used_bytes = GREATEST(0, storage_used_bytes - v_step)
                 WHERE id = v_owner
                RETURNING storage_used_bytes INTO v_user_used;
            END IF;
        END IF;
    END IF;

    -- Owner envelope across all of the owner's personal drives
    -- (quota <= 0 = unlimited, as in StorageUsageService).
    IF v_owner IS NOT NULL AND v_user_quota IS NOT NULL AND v_user_quota > 0
       AND v_user_used > v_user_quota THEN
        v_over := v_user_used - v_user_quota;
        WITH owned AS (
            SELECT d.id
              FROM storage.drives d
              JOIN storage.role_grants g
                ON g.resource_type = 'drive' AND g.resource_id = d.id
               AND g.role = 'owner' AND g.subject_type = 'user'
             WHERE d.kind = 'personal' AND g.subject_id = v_owner
        ), cand AS (
            SELECT v.id, v.size, f.drive_id,
                   SUM(v.size) OVER (ORDER BY v.superseded_at, v.id) AS cum
              FROM storage.file_versions v
              JOIN storage.files f ON f.id = v.file_id AND f.tenant_id = v.tenant_id
             WHERE f.drive_id IN (SELECT id FROM owned)
        ), gone AS (
            DELETE FROM storage.file_versions v
             USING cand
             WHERE v.id = cand.id AND cand.cum - cand.size < v_over
            RETURNING v.size, cand.drive_id
        ), per_drive AS (
            UPDATE storage.drives d
               SET used_bytes = GREATEST(0, d.used_bytes - g.bytes)
              FROM (SELECT drive_id, SUM(size)::bigint AS bytes FROM gone GROUP BY drive_id) g
             WHERE d.id = g.drive_id
            RETURNING g.bytes
        )
        SELECT COALESCE(SUM(bytes), 0) INTO v_step FROM per_drive;
        IF v_step > 0 THEN
            v_pruned := v_pruned + v_step;
            UPDATE auth.users SET storage_used_bytes = GREATEST(0, storage_used_bytes - v_step)
             WHERE id = v_owner;
        END IF;
    END IF;

    RETURN v_pruned;
END;
$$;

COMMENT ON FUNCTION storage.file_versions_settle(uuid, bigint) IS
    'Apply a version-history byte delta to a drive (and its personal owner), '
    'then prune the oldest versions while a drive cap or owner envelope is '
    'exceeded. Returns bytes pruned. Never deletes a file.';
