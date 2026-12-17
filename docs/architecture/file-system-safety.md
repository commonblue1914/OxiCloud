# Storage Safety

OxiCloud protects file integrity with two layers working together:

- PostgreSQL transactions for metadata
- Atomic blob writes for content

The result is a simple guarantee: operations either complete fully or fail cleanly enough to recover without corrupting user data.

## Storage Model

- Metadata such as names, folders, MIME types, quotas, and trash state lives in PostgreSQL
- File content is stored as content-addressed blobs under the storage backend
- Deduplication metadata is tracked separately so multiple files can reference the same content safely

## Metadata Safety

PostgreSQL protects metadata with ACID transactions.

- Single-row writes are atomic by default
- Multi-step operations use explicit transactions
- Foreign keys prevent orphaned references
- Unique constraints prevent illegal duplicates in the same scope
- Trash uses soft-delete semantics until permanent deletion is requested

## Content Safety

Blob writes rely on an atomic write pattern:

1. Write new content to a temporary file
2. `fsync` the file to push data and metadata to durable storage
3. Rename the temp file into its final content-addressed path
4. Sync parent directory metadata when needed

This prevents partially written blobs from appearing as valid stored content.

## Deduplication Notes

OxiCloud's deduplication pipeline uses BLAKE3 hashing and chunk manifest tracking. The storage layer can therefore reuse identical content while still keeping metadata changes transactional.

If content is stored successfully but the later metadata transaction fails, the content may remain as an unreferenced blob. That is a space leak, not a consistency leak, and can be cleaned up later.

## Upload Flow

```text
1. Receive content and spool it safely to storage
2. Finalize the content-addressed blob write
3. Begin metadata transaction
4. Insert or update file metadata in PostgreSQL
5. Commit
```

If step 1 or 2 fails, no metadata is committed. If step 4 or 5 fails, metadata rolls back and the storage layer can clean up unreferenced content later.

## Delete Flow

```text
1. Begin metadata transaction
2. Remove or soft-delete the metadata row
3. Commit
4. Decrement blob references and remove physical content when the refcount reaches zero
```

If the metadata transaction fails, the physical file is not considered deleted. If the refcount cleanup fails, the system may keep extra content on disk, but user-visible metadata remains correct.

## Replace Flow (MOVE and COPY onto an existing item)

```text
1. Check every permission: source, destination folder, and the item to replace
2. Begin metadata transaction
3. Lock the destination folder; stop if it is gone or in the trash
4. Move the item to replace to the trash
5. Put the moved, renamed or copied item in its place, in one statement
6. Commit
```

The destination is never taken away before the transfer is certain. If step 5
finds the name taken, the source gone, or anything else wrong, the item from
step 4 is back as if nothing had happened. Nothing that can fail runs between
the commit and the answer, so a move that happened is never reported as
failed.

- Every door goes through one service, `placement_service.rs`: `/webdav`,
  drive-root WebDAV, `/remote.php/dav`, REST and batch. The database part is
  `displacement.rs`. Do not build a replace out of a delete and a move.
- A move that also changes the name is one change. Going through the old name
  in the new folder, or the new name in the old folder, can collide with an
  item that has nothing to do with it.
- What is replaced goes to the trash of its drive, with its versions, and
  keeps counting against the quota until it is purged. Only with the trash
  switched off is it deleted for good.
- Only the exact item the caller saw is replaced. If something else has taken
  that place in the meantime, the answer is a conflict.
- The top folder of a drive is neither replaced nor moved: the whole drive
  hangs off it.
- An item never replaces itself or a folder it is in. WebDAV paths lose their
  empty segments before anything compares them (`without_empty_segments` in
  `dav_paths.rs`), because `a//b` and `a/b` are one folder.
- The lock from step 3 and the one that trashing or deleting a folder takes on
  everything below it keep each other out. Otherwise an item could arrive in a
  folder that is on its way to the trash: visible nowhere, and deleted with the
  folder later.
- REST rename and move, and batch move, never replace. A taken name is a 409.
- External mounts have no transaction and no trash, see
  [External mounts](/external-mounts#moving-and-renaming).

WebDAV answers as RFC 4918 says: 201 for a new name, 204 for a replaced item,
412 with `Overwrite: F`, 409 when the destination's folder does not exist.

## Why This Matters

- Crash resilience during uploads and deletes
- Safe recovery after power loss or host restarts
- Clean separation between metadata correctness and background storage cleanup
- Predictable behavior for trash, deduplication, and shared storage backends

## Related Pages

- [Internal Architecture](/architecture/)
- [Database Transactions](/architecture/database-transactions)
- [Storage Quotas](/architecture/storage-quotas)