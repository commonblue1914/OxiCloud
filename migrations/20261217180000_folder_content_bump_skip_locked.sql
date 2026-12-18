-- Uploads into one folder no longer queue behind that folder's row lock.
--
-- ── The regression ─────────────────────────────────────────────────────────
-- 20261103000008 gave folders a content clock (`content_modified_at`) and
-- bumps it from statement triggers on storage.files. Each bump is an UPDATE
-- of the parent folder's row, so the uploading transaction holds that row's
-- lock until it commits, and every other upload into the same folder waits
-- for it. 20260627000000 had removed exactly this from the tree-ETag bump
-- ("uploads take no folder-row locks"); the content clock brought it back,
-- and it bites in the commonest bulk case: many files into one folder.
-- Measured in the Dec 2026 benchmark: one user's 16 parallel uploads into
-- one folder spent 34 ms of each 39 ms insert waiting on this lock, and
-- topped out at 276 files/s, against 710 files/s for 16 users in 16 folders.
--
-- ── The fix ────────────────────────────────────────────────────────────────
-- File-side bumps take the folder row `FOR NO KEY UPDATE SKIP LOCKED`, the
-- shape 20261107000001 already uses for immediate tree-ETag bumps. A free
-- row (every single-writer case) is bumped in the writer's own statement,
-- exactly as before, with the same value. A row another transaction holds
-- is not waited for: the folder goes on `storage.tree_etag_dirty` with
-- `bump_content` set, and TreeEtagFlushService bumps its content clock
-- after this transaction commits, within one flush interval
-- (OXICLOUD_TREE_ETAG_FLUSH_MS, 500 ms by default).
--
-- Skipping alone would lose changes. The holder sets the clock to ITS
-- transaction start and may commit first; a reader could then see the new
-- clock without this entry, and later the entry under the same clock. The
-- queue row only becomes visible when this transaction commits, so the
-- flusher's bump always lands after the entry does. The flusher bumps to
-- GREATEST(NOW(), current), so it never moves the clock backwards.
--
-- `FOR NO KEY UPDATE` does not conflict with the `FOR KEY SHARE` that a
-- concurrent insert's foreign-key check takes on the same folder, so only
-- another content bump (or a rename, move or flush of that folder) makes a
-- writer skip.
--
-- ── What is deliberately unchanged ─────────────────────────────────────────
-- Folder-side triggers. A structural folder change bumps its parent's
-- content clock and then, in the same statement, its ancestors' tree
-- ETags (F4, 20261107000001). Statement triggers fire in name order, so
-- the content bump runs first; waiting there for the parent's lock is
-- what lets F4's SKIP LOCKED tree bump find the parent already held by
-- this transaction instead of deferring it to the queue. File-side tree
-- bumps were queue-only already, so files have no such interplay.
--
-- Which changes bump, and from which side: a file added, removed, renamed,
-- moved or trashed, as in 20261103000008. Only how the bump is applied
-- changes.
--
-- ── Rolling upgrade ────────────────────────────────────────────────────────
-- The new functions take effect for every app instance at once, but an
-- instance still running the old binary drains queue rows without reading
-- `bump_content`. A contended upload during that overlap can leave its
-- folder's content clock one burst behind until the folder next changes.
-- A single instance has no overlap: migrations run before its flusher
-- starts.
--
-- ── Cost ───────────────────────────────────────────────────────────────────
-- `ADD COLUMN … NOT NULL DEFAULT false` is metadata-only (PG 11+). The rest
-- replaces functions. No table is rewritten or scanned.

ALTER TABLE storage.tree_etag_dirty
    ADD COLUMN IF NOT EXISTS bump_content boolean NOT NULL DEFAULT false;

COMMENT ON COLUMN storage.tree_etag_dirty.bump_content IS
    'Also bump this folder''s own content_modified_at (its entry list changed). Set when a file-side content bump found the folder row locked by another transaction and deferred to the flusher; see migration 20261217180000.';

-- Bump the content clock of each folder in `p_folder_id` now if its row is
-- free, and queue it for the flusher if another transaction holds it.
-- Never waits. The tenant is copied from the folder row, as the M3 queue
-- triggers do, so the insert is right under a platform sweep too.
CREATE OR REPLACE FUNCTION storage.folder_content_bump_or_enqueue(p_folder_id uuid[])
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    IF coalesce(cardinality(p_folder_id), 0) = 0 THEN
        RETURN;
    END IF;

    WITH locked AS (
        SELECT f.id
          FROM storage.folders f
         WHERE f.id = ANY (p_folder_id)
         ORDER BY f.id
           FOR NO KEY UPDATE OF f SKIP LOCKED
    ),
    bumped AS (
        UPDATE storage.folders f
           SET content_modified_at = NOW()
          FROM locked l
         WHERE f.id = l.id
           AND f.content_modified_at IS DISTINCT FROM NOW()
    )
    INSERT INTO storage.tree_etag_dirty
           (lpath, folder_id, drive_id, tenant_id, bump_content)
    SELECT f.lpath, f.id, f.drive_id, f.tenant_id, true
      FROM storage.folders f
     WHERE f.id = ANY (p_folder_id)
       AND f.id NOT IN (SELECT id FROM locked);
END;
$$;

-- Files, INSERT and DELETE (one body, both transition tables are
-- `changed_rows`). Same targets as 20261103000008.
CREATE OR REPLACE FUNCTION storage.bump_folder_content_from_files_stmt()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;
    PERFORM storage.folder_content_bump_or_enqueue(ARRAY(
        SELECT DISTINCT folder_id
          FROM changed_rows
         WHERE folder_id IS NOT NULL));
    RETURN NULL;
END;
$$;

-- Files, UPDATE: a move changes the entry list of the source folder AND
-- the destination. Same targets as 20261103000008.
CREATE OR REPLACE FUNCTION storage.bump_folder_content_from_files_stmt_upd()
RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF pg_trigger_depth() > 1 THEN
        RETURN NULL;
    END IF;
    PERFORM storage.folder_content_bump_or_enqueue(ARRAY(
        WITH changed AS (
            SELECT o.folder_id AS old_fid, n.folder_id AS new_fid
              FROM old_rows o
              JOIN new_rows n USING (id)
             WHERE (o.name, o.folder_id, o.is_trashed)
                   IS DISTINCT FROM
                   (n.name, n.folder_id, n.is_trashed)
        )
        SELECT old_fid FROM changed WHERE old_fid IS NOT NULL
        UNION
        SELECT new_fid FROM changed WHERE new_fid IS NOT NULL));
    RETURN NULL;
END;
$$;
