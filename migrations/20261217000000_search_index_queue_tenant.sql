-- M3 phase A: content search per tenant.
--
-- Search is now served in multi-tenant mode. The content-index worker
-- finds the tenants with queued rows and drains each one inside that
-- tenant's scope (docs/architecture/multi-tenancy.md § Search).
--
-- 1. The queue triggers name the tenant of the file row they saw instead
--    of taking the column default (the connection's tenant). Under a
--    request scope the two agree, because row-level security only lets a
--    tenant touch its own files. Under a platform sweep the default is
--    NULL and the insert would fail NOT NULL, aborting the sweep's own
--    statement. Copying the row's tenant is right in both.
--
-- 2. An index for the worker's per-tick question "which tenants have
--    queued rows" and its per-tenant drain (ORDER BY id under the
--    tenant's row-level security).

CREATE OR REPLACE FUNCTION storage.enqueue_search_from_files_stmt()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        INSERT INTO storage.search_index_dirty (file_id, op, tenant_id)
        SELECT id, 'upsert', tenant_id FROM changed_rows WHERE NOT is_trashed;
    ELSE
        INSERT INTO storage.search_index_dirty (file_id, op, tenant_id)
        SELECT id, 'delete', tenant_id FROM changed_rows;
    END IF;

    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION storage.enqueue_search_from_files_stmt_upd()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO storage.search_index_dirty (file_id, op, tenant_id)
    SELECT n.id,
           CASE WHEN n.is_trashed THEN 'delete' ELSE 'upsert' END,
           n.tenant_id
      FROM old_rows o
      JOIN new_rows n USING (id)
     WHERE (o.name, o.blob_hash, o.is_trashed)
           IS DISTINCT FROM
           (n.name, n.blob_hash, n.is_trashed);

    RETURN NULL;
END;
$$;

CREATE INDEX IF NOT EXISTS idx_search_index_dirty_tenant
    ON storage.search_index_dirty (tenant_id, id);
