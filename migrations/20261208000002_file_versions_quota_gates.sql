-- The drive and user quota gates count current content, as the tenant
-- gate does (multi-tenant fork, M2 phase B follow-up).
--
-- Phase A's rule (project owner, 2026-12-06): old versions count against
-- the quota, the oldest are pruned when a save would go over, and a save
-- is never refused because of history alone. Phase A applied it after a
-- save had kept a version (`storage.file_versions_settle`), but the
-- pre-write gates still compared the drive's and the user's counters,
-- history included, with the quota: a write that fits in the space
-- current content leaves free was refused while old versions filled it.
-- The tenant gate (20261208000000_tenant_quotas.sql) already counts
-- current content only, and prunes once the write has landed.
--
-- Here, `file_versions_room`: what a gate asks when its counter would
-- refuse a write. It only reads. Pruning stays where it was, after the
-- write: the usage-delta hooks call `file_versions_settle(drive, 0)` when
-- the write took a drive cap or an envelope over (StorageUsageService),
-- and the hourly `file_versions_retention` job is the catch-all. A gate
-- never deletes history itself, so a write that is refused or fails
-- after the gate costs none.
--
-- Design: docs/architecture/file-versions.md § Quota.
--
-- Cost: one function, no table touched. A gate calls it only where its
-- counter would otherwise refuse; it sums the history of one drive (or
-- of one user's personal drives), the same reads the settle does.

-- Does a write of `p_additional` bytes fit beside the CURRENT content of
-- the drive (its cap) and of the user's personal drives (the envelope)?
-- Either argument may be NULL: a gate that checks only one of them.
--
-- Each counter includes version history; current content is the counter
-- less the history it covers. The envelope's history is that of the
-- user's personal drives (owner grant), the drives the envelope sums.
-- Unlimited (drive quota NULL, user quota <= 0) always fits.
CREATE FUNCTION storage.file_versions_room(
    p_drive_id uuid, p_user_id uuid, p_additional bigint)
RETURNS boolean
LANGUAGE plpgsql STABLE AS $$
DECLARE
    v_over    bigint;
    v_history bigint;
BEGIN
    IF p_drive_id IS NOT NULL THEN
        SELECT d.used_bytes + p_additional - d.quota_bytes INTO v_over
          FROM storage.drives d
         WHERE d.id = p_drive_id AND d.quota_bytes IS NOT NULL;
        IF v_over > 0 THEN
            SELECT COALESCE(SUM(v.size), 0) INTO v_history
              FROM storage.file_versions v
              JOIN storage.files f ON f.id = v.file_id AND f.tenant_id = v.tenant_id
             WHERE f.drive_id = p_drive_id;
            IF v_history < v_over THEN
                RETURN false;
            END IF;
        END IF;
    END IF;

    IF p_user_id IS NOT NULL THEN
        SELECT u.storage_used_bytes + p_additional - u.storage_quota_bytes INTO v_over
          FROM auth.users u
         WHERE u.id = p_user_id AND u.storage_quota_bytes > 0;
        IF v_over > 0 THEN
            SELECT COALESCE(SUM(v.size), 0) INTO v_history
              FROM storage.file_versions v
              JOIN storage.files f ON f.id = v.file_id AND f.tenant_id = v.tenant_id
              JOIN storage.drives d ON d.id = f.drive_id AND d.kind = 'personal'
              JOIN storage.role_grants g
                ON g.resource_type = 'drive' AND g.resource_id = d.id
               AND g.role = 'owner' AND g.subject_type = 'user'
             WHERE g.subject_id = p_user_id;
            IF v_history < v_over THEN
                RETURN false;
            END IF;
        END IF;
    END IF;

    RETURN true;
END;
$$;

COMMENT ON FUNCTION storage.file_versions_room(uuid, uuid, bigint) IS
    'Whether a write of p_additional bytes fits the drive cap and the user envelope '
    'counting current content only (version history gives way). Read-only: '
    'file_versions_settle prunes once the write has landed.';
