-- Resumable uploads (tus 1.0.0) — multi-tenant fork, M2 phase D.
--
-- One row per upload: who started it, where it will land, how many bytes
-- are durably stored and until when it is kept. The row is the ONLY
-- source of the offset a client is told; a part file on disk that the
-- row does not list does not exist as far as the protocol is concerned.
--
-- Design: docs/architecture/resumable-uploads.md.
--
-- Tenant-scoped like every other tenant-owned table
-- (20261206000000_tenants.sql § 8): `tenant_id`, row-level security, and
-- a composite foreign key to the user, so a row of one tenant can neither
-- be read by nor point into another (tests/multi_tenant_db_isolation.rs
-- steps 8-9 enforce both for every table).
--
-- Cost (src/AGENTS.md § Migrations): creates one empty table and two
-- indexes on it. No existing table is touched.

CREATE TABLE storage.resumable_uploads (
    id                 uuid        NOT NULL DEFAULT gen_random_uuid() PRIMARY KEY,
    tenant_id          uuid        NOT NULL DEFAULT auth.current_tenant_id()
                       REFERENCES auth.tenants(id),
    -- The creator. Only this user may see, continue or terminate it.
    user_id            uuid        NOT NULL,

    -- Where it lands. Exactly one of the two: a new file in `folder_id`,
    -- or new content for the existing file `file_id`. Records, not
    -- relationships: the target is re-resolved and re-authorized when the
    -- upload completes, so a target deleted meanwhile is a refusal then,
    -- not a cascade that silently drops a half-sent upload.
    folder_id          uuid,
    file_id            uuid,
    filename           text        NOT NULL,
    mime_type          text        NOT NULL,
    -- Client-asserted source mtime, epoch seconds, already validated.
    source_modified_at bigint,

    -- Conflict rules, fixed when the upload is created
    -- (docs/architecture/resumable-uploads.md § Conflicts).
    on_conflict        text        NOT NULL DEFAULT 'fail'
                       CHECK (on_conflict IN ('fail', 'rename', 'replace')),
    -- The content hash the client started from (If-Match), for an update.
    base_hash          text,
    on_stale           text        NOT NULL DEFAULT 'fail'
                       CHECK (on_stale IN ('fail', 'conflicted_copy')),

    -- The Upload-Metadata header as sent, echoed on HEAD.
    metadata           text        NOT NULL DEFAULT '',

    upload_length      bigint      NOT NULL CHECK (upload_length >= 0),
    -- Bytes durably stored AND recorded. Moves only by the conditional
    -- UPDATE in resumable_upload_pg_repository.rs, after the part file
    -- was fsynced.
    upload_offset      bigint      NOT NULL DEFAULT 0,
    -- Part files in assembly order, with the size each must have. A part
    -- whose size on disk differs is corruption and the upload refuses to
    -- complete rather than assemble it.
    parts              text[]      NOT NULL DEFAULT '{}',
    part_sizes         bigint[]    NOT NULL DEFAULT '{}',

    -- active     → accepting bytes (or fully received, not yet a file)
    -- completing → being turned into a file by one request
    -- completed  → a file; kept until expiry so a client that lost the
    --              final response still reads offset = length
    state              text        NOT NULL DEFAULT 'active'
                       CHECK (state IN ('active', 'completing', 'completed')),
    completing_since   timestamptz,
    result_file_id     uuid,

    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    expires_at         timestamptz NOT NULL,

    CONSTRAINT resumable_uploads_offset_check
        CHECK (upload_offset >= 0 AND upload_offset <= upload_length),
    CONSTRAINT resumable_uploads_target_check
        CHECK ((folder_id IS NULL) <> (file_id IS NULL)),
    CONSTRAINT resumable_uploads_parts_check
        CHECK (cardinality(parts) = cardinality(part_sizes)),
    -- CASCADE: an upload cannot outlive its creator. Its part files are
    -- then orphans, which the expiry job removes.
    CONSTRAINT resumable_uploads_user_fkey
        FOREIGN KEY (user_id, tenant_id)
        REFERENCES auth.users (id, tenant_id) ON DELETE CASCADE
);

COMMENT ON TABLE storage.resumable_uploads IS
    'Durable state of a resumable (tus) upload. upload_offset is the only '
    'offset ever reported to a client. See docs/architecture/resumable-uploads.md.';

-- In-flight budget per user (and, summed, per tenant) at creation.
CREATE INDEX idx_resumable_uploads_user_open
    ON storage.resumable_uploads (user_id)
    WHERE state <> 'completed';
-- Expiry sweep, in id order within the expired set.
CREATE INDEX idx_resumable_uploads_expires
    ON storage.resumable_uploads (expires_at);

ALTER TABLE storage.resumable_uploads ENABLE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON storage.resumable_uploads
    USING (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope())
    WITH CHECK (tenant_id = auth.current_tenant_id() OR auth.in_platform_scope());
