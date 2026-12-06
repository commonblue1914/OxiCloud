-- Multi-tenant core (M1): tenants, hostname bindings, memberships, a
-- tenant_id on every tenant-owned table, tenant-agreeing foreign keys,
-- per-tenant uniqueness, and row-level security policies.
--
-- Design: docs/plan/multi-tenant-m0-inventory.md § 6,
-- docs/architecture/multi-tenancy.md.
--
-- ── What an existing (single-tenant) install sees ─────────────────────
--
-- Every existing row belongs to the DEFAULT tenant
-- `00000000-0000-4000-8000-000000000001`. Nothing else changes for it:
-- the server runs in single-tenant mode unless OXICLOUD_MULTI_TENANT is
-- set, and in that mode every connection carries the default tenant.
-- Existing blobs stay at their current storage paths (decision recorded
-- in the plan); only tenants created later get their own namespace.
--
-- ── Cost at 10k-user scale (src/AGENTS.md § Migrations) ───────────────
--
-- * `ADD COLUMN tenant_id uuid NOT NULL DEFAULT '<constant>'` is
--   metadata-only on PG 11+ (stored "missing value"); no table rewrite,
--   no trigger fires, so `files_bump_tree_etag_upd` and
--   `files_enqueue_search_upd` are not involved. The column default is
--   then switched to `auth.current_tenant_id()`, which affects only
--   future INSERTs.
-- * Per-tenant uniqueness and the composite foreign keys build one
--   btree per parent table — `(id, tenant_id)` — and re-validate each
--   child's foreign key: O(N log N) for the index builds, O(N) index
--   probes for validation, inside this migration's transaction. On a
--   large `storage.files` this is the long step; raise
--   `statement_timeout` for the window if the role sets one. Nothing is
--   rewritten and no trigger fires, so a failure rolls everything back.
-- * The membership backfill is one INSERT … SELECT over `auth.users`:
--   O(users).
--
-- ── Row-level security: why ENABLE and not FORCE ──────────────────────
--
-- The policies bind the RUNTIME role, which in multi-tenant mode must
-- be a separate role that neither owns these tables nor has BYPASSRLS
-- (checked at boot, refused otherwise). The owner (migration) role is
-- deliberately NOT forced: a future data migration running as owner must
-- see every tenant's rows. Forcing RLS on the owner would make such a
-- migration silently process only the default tenant, which is exactly
-- the "skips work but reports success" failure this project forbids.

-- ── 1. Tenant registry ─────────────────────────────────────────────────

CREATE TABLE auth.tenants (
    id           uuid PRIMARY KEY,
    slug         text NOT NULL UNIQUE
                 CHECK (slug ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    display_name text NOT NULL,
    state        text NOT NULL DEFAULT 'active'
                 CHECK (state IN ('active', 'suspended')),
    created_at   timestamptz NOT NULL DEFAULT now(),
    updated_at   timestamptz NOT NULL DEFAULT now()
);

COMMENT ON TABLE auth.tenants IS
    'Isolation boundary. id is immutable (trigger) and is the only key other tables reference.';

CREATE FUNCTION auth.tenants_immutable_id() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.id <> OLD.id THEN
        RAISE EXCEPTION 'auth.tenants.id is immutable' USING ERRCODE = '23514';
    END IF;
    NEW.updated_at := now();
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_tenants_immutable_id
    BEFORE UPDATE ON auth.tenants
    FOR EACH ROW EXECUTE FUNCTION auth.tenants_immutable_id();

-- Registered hostnames route browser and API traffic to a tenant. Stored
-- lowercase without port; the server normalises the request host the
-- same way before the lookup.
CREATE TABLE auth.tenant_hostnames (
    hostname   text PRIMARY KEY
               CHECK (hostname = lower(hostname) AND hostname ~ '^[a-z0-9.-]+$'),
    tenant_id  uuid NOT NULL REFERENCES auth.tenants(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX idx_tenant_hostnames_tenant ON auth.tenant_hostnames (tenant_id);

INSERT INTO auth.tenants (id, slug, display_name)
VALUES ('00000000-0000-4000-8000-000000000001', 'default', 'Default');

-- ── 2. The per-connection tenant ───────────────────────────────────────
--
-- The server writes `oxicloud.tenant_id` on every connection it checks
-- out of its pools (src/infrastructure/db.rs): the request's tenant, or
-- the EMPTY string when there is none. Empty means "no tenant": every
-- policy below then matches nothing and every INSERT fails NOT NULL.
--
-- A session that never set the variable at all (an operator's psql, a
-- maintenance script, a migration) reads as the default tenant, so an
-- existing single-tenant install keeps working from the command line.
-- The server's own connections are never in that state.
CREATE FUNCTION auth.current_tenant_id() RETURNS uuid
LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT CASE
        WHEN current_setting('oxicloud.tenant_id', true) IS NULL
            THEN '00000000-0000-4000-8000-000000000001'::uuid
        WHEN current_setting('oxicloud.tenant_id', true) IN ('', '*')
            THEN NULL
        ELSE current_setting('oxicloud.tenant_id', true)::uuid
    END
$$;

-- '*' is the server's platform sweep (`tenant_context::platform_scope`):
-- system loops that update rows of every tenant, such as the folder-etag
-- flush. It reads and updates all tenants' rows, but has no tenant of its
-- own, so an INSERT that does not name its tenant_id still fails NOT NULL.
-- A request is never in this scope: the tenant layer only sets concrete
-- tenants.
CREATE FUNCTION auth.in_platform_scope() RETURNS boolean
LANGUAGE sql STABLE PARALLEL SAFE AS $$
    SELECT coalesce(current_setting('oxicloud.tenant_id', true) = '*', false)
$$;

-- ── 3. tenant_id on every tenant-owned table ───────────────────────────
--
-- Platform-level tables stay unscoped: auth.tenants, auth.tenant_hostnames,
-- auth.admin_settings (instance settings) and storage.drive_policy_defaults.
--
-- Job runs ARE scoped: a job runs once per tenant (src/infrastructure/
-- scheduler), and each tenant's run keeps its own cursor and findings. A
-- shared run row would hand tenant A's pause cursor to tenant B's run.

-- Dropped explicitly at the end, not ON COMMIT: the test harness
-- (tests/common/init-test-schema.sh) applies migrations with plain psql,
-- where every statement commits on its own.
CREATE TEMPORARY TABLE _mt_tables (rel regclass PRIMARY KEY);
INSERT INTO _mt_tables (rel) VALUES
    ('auth.users'), ('auth.sessions'), ('auth.app_passwords'),
    ('auth.device_codes'), ('auth.magic_link_tokens'),
    ('auth.subject_groups'), ('auth.subject_group_members'),
    ('auth.user_favorites'), ('auth.user_files'), ('auth.user_recent_files'),
    ('storage.drives'), ('storage.folders'), ('storage.files'),
    ('storage.blobs'), ('storage.chunk_manifests'), ('storage.pending_actions'),
    ('storage.content_derived_blobs'), ('storage.content_metadata'),
    ('storage.blob_extracted_text'), ('storage.file_attached_blobs'),
    ('storage.file_content_touches'), ('storage.role_grants'),
    ('storage.shares'), ('storage.external_mounts'),
    ('storage.webdav_dead_properties'), ('storage.nextcloud_object_ids'),
    ('storage.search_index_dirty'), ('storage.tree_etag_dirty'),
    ('storage.folder_sync_changes'), ('storage.folder_sync_watermark'),
    ('caldav.calendars'), ('caldav.calendar_events'), ('caldav.calendar_todos'),
    ('caldav.calendar_properties'), ('caldav.calendar_sync_changes'),
    ('caldav.calendar_sync_watermark'),
    ('carddav.address_books'), ('carddav.contacts'), ('carddav.contact_groups'),
    ('carddav.group_memberships'), ('carddav.contact_sync_changes'),
    ('carddav.contact_sync_watermark'),
    ('audio.content_metadata'), ('audio.playlists'), ('audio.playlist_items'),
    ('faces.faces'), ('faces.persons'),
    ('notif.notifications'),
    ('collab.doc_sessions'),
    ('jobs.recoverable_runs'), ('jobs.run_findings');

DO $$
DECLARE
    t regclass;
    short text;
BEGIN
    FOR t IN SELECT rel FROM _mt_tables LOOP
        short := (SELECT relname FROM pg_class WHERE oid = t);
        -- Metadata-only: constant default, no rewrite.
        EXECUTE format(
            'ALTER TABLE %s ADD COLUMN tenant_id uuid NOT NULL '
            'DEFAULT ''00000000-0000-4000-8000-000000000001''::uuid',
            t);
        -- Future rows take the connection's tenant, or fail NOT NULL.
        EXECUTE format(
            'ALTER TABLE %s ALTER COLUMN tenant_id SET DEFAULT auth.current_tenant_id()',
            t);
        EXECUTE format(
            'ALTER TABLE %s ADD CONSTRAINT %I FOREIGN KEY (tenant_id) '
            'REFERENCES auth.tenants(id)',
            t, short || '_tenant_fk');
    END LOOP;
END
$$;

-- ── 4. Memberships ─────────────────────────────────────────────────────
--
-- Authentication identifies the user; an ACTIVE membership in the
-- request's tenant is what lets the session act there. In M1 a local
-- account belongs to exactly one tenant (auth.users.tenant_id), so the
-- membership row is created with the user and carries its state.

ALTER TABLE auth.users
    ADD CONSTRAINT users_id_tenant_key UNIQUE (id, tenant_id);

CREATE TABLE auth.tenant_memberships (
    tenant_id  uuid NOT NULL DEFAULT auth.current_tenant_id()
               REFERENCES auth.tenants(id),
    user_id    uuid NOT NULL,
    state      text NOT NULL DEFAULT 'active'
               CHECK (state IN ('active', 'suspended')),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, user_id),
    CONSTRAINT tenant_memberships_user_fk
        FOREIGN KEY (user_id, tenant_id)
        REFERENCES auth.users (id, tenant_id) ON DELETE CASCADE
);

CREATE INDEX idx_tenant_memberships_user ON auth.tenant_memberships (user_id);

INSERT INTO auth.tenant_memberships (tenant_id, user_id)
SELECT tenant_id, id FROM auth.users;

CREATE FUNCTION auth.create_membership_for_new_user() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO auth.tenant_memberships (tenant_id, user_id)
    VALUES (NEW.tenant_id, NEW.id)
    ON CONFLICT DO NOTHING;
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_users_create_membership
    AFTER INSERT ON auth.users
    FOR EACH ROW EXECUTE FUNCTION auth.create_membership_for_new_user();

INSERT INTO _mt_tables (rel) VALUES ('auth.tenant_memberships');

-- ── 5. Per-tenant uniqueness ───────────────────────────────────────────
--
-- Constraint names are kept, so error mapping that keys off them
-- (pg_error.rs) still recognises a duplicate username or email.

ALTER TABLE auth.users DROP CONSTRAINT users_username_key;
ALTER TABLE auth.users ADD CONSTRAINT users_username_key UNIQUE (tenant_id, username);
ALTER TABLE auth.users DROP CONSTRAINT users_email_key;
ALTER TABLE auth.users ADD CONSTRAINT users_email_key UNIQUE (tenant_id, email);

DROP INDEX auth.idx_users_federation;
CREATE UNIQUE INDEX idx_users_federation
    ON auth.users (tenant_id, federation_kind, federation_issuer, federation_subject)
    WHERE federation_kind IS NOT NULL;

-- One owner per tenant (was: one per server).
DROP INDEX auth.idx_users_single_owner;
CREATE UNIQUE INDEX idx_users_single_owner
    ON auth.users (tenant_id)
    WHERE role = 'owner'::auth.userrole;

-- One active run per job PER TENANT (was: per server).
DROP INDEX jobs.one_active_run_per_job;
CREATE UNIQUE INDEX one_active_run_per_job
    ON jobs.recoverable_runs (tenant_id, job_name)
    WHERE status IN ('Running', 'Paused', 'CancelRequested');

ALTER TABLE auth.subject_groups DROP CONSTRAINT subject_groups_name_uq;
ALTER TABLE auth.subject_groups ADD CONSTRAINT subject_groups_name_uq UNIQUE (tenant_id, name);

-- Content identity becomes (tenant, hash): the same bytes in two tenants
-- are two blobs with independent reference counts and lifecycles.
ALTER TABLE storage.blobs DROP CONSTRAINT blobs_pkey;
ALTER TABLE storage.blobs ADD CONSTRAINT blobs_pkey PRIMARY KEY (tenant_id, hash);
ALTER TABLE storage.chunk_manifests DROP CONSTRAINT chunk_manifests_pkey;
ALTER TABLE storage.chunk_manifests ADD CONSTRAINT chunk_manifests_pkey PRIMARY KEY (tenant_id, file_hash);
ALTER TABLE storage.pending_actions DROP CONSTRAINT pending_actions_pkey;
ALTER TABLE storage.pending_actions ADD CONSTRAINT pending_actions_pkey PRIMARY KEY (tenant_id, hash, action);
ALTER TABLE storage.content_derived_blobs DROP CONSTRAINT content_derived_blobs_pkey;
ALTER TABLE storage.content_derived_blobs ADD CONSTRAINT content_derived_blobs_pkey PRIMARY KEY (tenant_id, source_hash, kind, variant);
ALTER TABLE storage.content_metadata DROP CONSTRAINT content_metadata_pkey;
ALTER TABLE storage.content_metadata ADD CONSTRAINT content_metadata_pkey PRIMARY KEY (tenant_id, source_hash);
ALTER TABLE storage.blob_extracted_text DROP CONSTRAINT blob_extracted_text_pkey;
ALTER TABLE storage.blob_extracted_text ADD CONSTRAINT blob_extracted_text_pkey PRIMARY KEY (tenant_id, blob_hash);
ALTER TABLE audio.content_metadata DROP CONSTRAINT content_metadata_pkey;
ALTER TABLE audio.content_metadata ADD CONSTRAINT content_metadata_pkey PRIMARY KEY (tenant_id, source_hash);

-- ── 6. Tenant-agreeing foreign keys ────────────────────────────────────
--
-- Every existing foreign key between two tenant-owned tables is replaced
-- by the same key extended with tenant_id, keeping its name and its
-- ON DELETE action, so a row can never point at another tenant's row.
--
-- ON DELETE SET NULL needs PG 15's column list (`SET NULL (col)`) to
-- avoid nulling tenant_id too. On PG 13/14 those keys stay single-column
-- (NOTICE below); multi-tenant mode requires PG 15+ and refuses to start
-- otherwise, so this gap exists only where it cannot be exercised.
--
-- Referential checks run outside row-level security, so these hold
-- whatever role writes the row.

DO $$
DECLARE
    fk record;
    pg15 boolean := current_setting('server_version_num')::int >= 150000;
    parent_key text;
    action text;
BEGIN
    FOR fk IN
        SELECT c.oid, c.conname, c.conrelid::regclass AS child, c.confrelid::regclass AS parent,
               c.confdeltype,
               (SELECT attname FROM pg_attribute WHERE attrelid = c.conrelid AND attnum = c.conkey[1]) AS col,
               (SELECT attname FROM pg_attribute WHERE attrelid = c.confrelid AND attnum = c.confkey[1]) AS pcol
          FROM pg_constraint c
         WHERE c.contype = 'f'
           AND cardinality(c.conkey) = 1
           AND c.conrelid IN (SELECT rel FROM _mt_tables)
           AND c.confrelid IN (SELECT rel FROM _mt_tables)
           AND c.conname NOT LIKE '%\_tenant\_fk'
         ORDER BY c.conrelid::regclass::text, c.conname
    LOOP
        IF fk.pcol <> 'id' THEN
            RAISE EXCEPTION 'unexpected foreign key target %.% in %', fk.parent, fk.pcol, fk.conname;
        END IF;

        IF fk.confdeltype = 'n' AND NOT pg15 THEN
            RAISE NOTICE 'tenant FK: keeping single-column % (ON DELETE SET NULL needs PG 15)', fk.conname;
            CONTINUE;
        END IF;

        action := CASE fk.confdeltype
            WHEN 'c' THEN 'ON DELETE CASCADE'
            WHEN 'n' THEN format('ON DELETE SET NULL (%I)', fk.col)
            WHEN 'r' THEN 'ON DELETE RESTRICT'
            ELSE 'ON DELETE NO ACTION'
        END;

        parent_key := (SELECT relname FROM pg_class WHERE oid = fk.parent) || '_id_tenant_key';
        IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = parent_key AND conrelid = fk.parent) THEN
            EXECUTE format('ALTER TABLE %s ADD CONSTRAINT %I UNIQUE (id, tenant_id)', fk.parent, parent_key);
        END IF;

        EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', fk.child, fk.conname);
        EXECUTE format(
            'ALTER TABLE %s ADD CONSTRAINT %I FOREIGN KEY (%I, tenant_id) '
            'REFERENCES %s (id, tenant_id) %s',
            fk.child, fk.conname, fk.col, fk.parent, action);
    END LOOP;
END
$$;

-- Grants are polymorphic `(subject_type, subject_id, resource_type,
-- resource_id)`, which no foreign key can express. A trigger enforces
-- the tenant rule instead: a subject or resource that exists must be in
-- the grant's tenant.
--
-- A party that does not exist is let through, as it always was: grants
-- have never had a foreign key (the service validates its inputs, and a
-- deleted resource's grants are swept later by grant cleanup), so
-- refusing dangling ids here would change single-tenant behaviour for
-- no isolation gain — a row naming nothing exposes nothing.
--
-- SECURITY DEFINER, so the lookups run as the owning role, which
-- row-level security does not bind (ENABLE, not FORCE). Run as the
-- caller, another tenant's row would be INVISIBLE, read as "does not
-- exist", and pass — the exact hole this trigger closes.
CREATE FUNCTION storage.check_role_grant_tenant() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    v_subject_tenant  uuid;
    v_resource_tenant uuid;
BEGIN
    v_subject_tenant := CASE NEW.subject_type
        WHEN 'user'  THEN (SELECT tenant_id FROM auth.users          WHERE id = NEW.subject_id)
        WHEN 'group' THEN (SELECT tenant_id FROM auth.subject_groups WHERE id = NEW.subject_id)
        WHEN 'token' THEN (SELECT tenant_id FROM storage.shares      WHERE id = NEW.subject_id)
    END;
    v_resource_tenant := CASE NEW.resource_type
        WHEN 'file'         THEN (SELECT tenant_id FROM storage.files          WHERE id = NEW.resource_id)
        WHEN 'folder'       THEN (SELECT tenant_id FROM storage.folders        WHERE id = NEW.resource_id)
        WHEN 'drive'        THEN (SELECT tenant_id FROM storage.drives         WHERE id = NEW.resource_id)
        WHEN 'calendar'     THEN (SELECT tenant_id FROM caldav.calendars       WHERE id = NEW.resource_id)
        WHEN 'address_book' THEN (SELECT tenant_id FROM carddav.address_books  WHERE id = NEW.resource_id)
        WHEN 'playlist'     THEN (SELECT tenant_id FROM audio.playlists        WHERE id = NEW.resource_id)
    END;

    IF v_subject_tenant IS NOT NULL AND v_subject_tenant <> NEW.tenant_id THEN
        RAISE EXCEPTION 'role grant subject %:% is not in tenant %',
            NEW.subject_type, NEW.subject_id, NEW.tenant_id
            USING ERRCODE = '23503';
    END IF;
    IF v_resource_tenant IS NOT NULL AND v_resource_tenant <> NEW.tenant_id THEN
        RAISE EXCEPTION 'role grant resource %:% is not in tenant %',
            NEW.resource_type, NEW.resource_id, NEW.tenant_id
            USING ERRCODE = '23503';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER trg_role_grants_tenant
    BEFORE INSERT OR UPDATE OF subject_type, subject_id, resource_type, resource_id, tenant_id
    ON storage.role_grants
    FOR EACH ROW EXECUTE FUNCTION storage.check_role_grant_tenant();

-- ── 7. Content-keyed SQL functions name their tenant ───────────────────
--
-- Row-level security already confines these to the connection's tenant;
-- the explicit predicate makes them correct for a role that bypasses it
-- (the owner, a superuser), where two tenants can hold the same hash.

CREATE OR REPLACE FUNCTION storage.decrement_blob_ref()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    -- Manifest-first, mirroring the increment side. We touch ONE
    -- counter and return — the manifest reap + chunk walk + hook
    -- firing lives in `dedup_gc` where Rust callbacks can run.
    IF EXISTS (
        SELECT 1 FROM storage.chunk_manifests
         WHERE file_hash = OLD.blob_hash
           AND tenant_id = OLD.tenant_id
    ) THEN
        UPDATE storage.chunk_manifests
           SET ref_count = GREATEST(ref_count - 1, 0)
         WHERE file_hash = OLD.blob_hash
           AND tenant_id = OLD.tenant_id;
    ELSE
        -- Legacy whole-file blob path: no manifest, blob is referenced
        -- directly by this file row.
        UPDATE storage.blobs
           SET ref_count   = GREATEST(ref_count - 1, 0),
               orphaned_at = CASE
                                WHEN GREATEST(ref_count - 1, 0) = 0
                                THEN now()
                                ELSE orphaned_at
                             END
         WHERE hash = OLD.blob_hash
           AND tenant_id = OLD.tenant_id;
    END IF;

    RETURN OLD;
END;
$function$;

CREATE OR REPLACE FUNCTION storage.add_blob_references(p_hashes text[])
 RETURNS text[]
 LANGUAGE plpgsql
AS $function$
DECLARE
    v_unmatched TEXT[];
    v_tenant    uuid := auth.current_tenant_id();
BEGIN
    IF p_hashes IS NULL OR cardinality(p_hashes) = 0 THEN
        RETURN ARRAY[]::TEXT[];
    END IF;

    WITH hc AS (
        SELECT h AS blob_hash, COUNT(*)::int AS cnt
          FROM unnest(p_hashes) AS h
         WHERE h IS NOT NULL
         GROUP BY h
    ),
    bumped_manifests AS (
        UPDATE storage.chunk_manifests m
           SET ref_count = m.ref_count + hc.cnt
          FROM hc
         WHERE m.file_hash = hc.blob_hash
           AND m.tenant_id = v_tenant
        RETURNING m.file_hash
    ),
    bumped_blobs AS (
        UPDATE storage.blobs b
           SET ref_count   = b.ref_count + hc.cnt,
               orphaned_at = NULL
          FROM hc
         WHERE b.hash = hc.blob_hash
           AND b.tenant_id = v_tenant
           AND NOT EXISTS (
                   SELECT 1 FROM bumped_manifests WHERE file_hash = hc.blob_hash
               )
        RETURNING b.hash
    )
    SELECT COALESCE(array_agg(hc.blob_hash), ARRAY[]::TEXT[])
      INTO v_unmatched
      FROM hc
     WHERE NOT EXISTS (SELECT 1 FROM bumped_manifests WHERE file_hash = hc.blob_hash)
       AND NOT EXISTS (SELECT 1 FROM bumped_blobs     WHERE hash      = hc.blob_hash);

    RETURN v_unmatched;
END;
$function$;

CREATE OR REPLACE FUNCTION storage.sync_media_sort_date_from_content()
 RETURNS trigger
 LANGUAGE plpgsql
AS $function$
BEGIN
    NEW.media_sort_date := COALESCE(
        (SELECT m.created_at
           FROM storage.content_metadata m
          WHERE m.source_hash = NEW.blob_hash
            AND m.tenant_id = NEW.tenant_id),
        NEW.content_modified_at
    );
    RETURN NEW;
END;
$function$;

-- ── 8. Row-level security ──────────────────────────────────────────────

DO $$
DECLARE
    t regclass;
BEGIN
    FOR t IN SELECT rel FROM _mt_tables LOOP
        EXECUTE format('ALTER TABLE %s ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON %s '
            'USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope()) '
            'WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())',
            t);
    END LOOP;
END
$$;

-- Views run with their OWNER's rights unless told otherwise, and the
-- owner is not bound by the policies above: without this, a runtime
-- role reading `storage.trash_items` would see every tenant's trash.
-- `security_invoker` is PG 15+; multi-tenant mode refuses to start on
-- older servers for this reason.
DO $$
BEGIN
    IF current_setting('server_version_num')::int >= 150000 THEN
        EXECUTE 'ALTER VIEW storage.trash_items SET (security_invoker = true)';
        EXECUTE 'ALTER VIEW storage.drives_effective SET (security_invoker = true)';
    END IF;
END
$$;

DROP TABLE _mt_tables;
