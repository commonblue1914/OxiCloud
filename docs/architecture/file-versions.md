# File Versions

> Status: **M2 phase A of the multi-tenant fork.** On by default
> (`OXICLOUD_ENABLE_FILE_VERSIONS`). Plan and phase order:
> `docs/plan/multi-tenant-m2.md`.

Every change to a file's content keeps the bytes it replaced as an
**immutable version**. A version can be listed, downloaded byte for byte,
restored, or deleted. Versions are tenant-scoped like every other file
row, count against quota, and are pruned oldest-first when a save needs
the space.

## One write path

A version is written in exactly one place: the content swap in
`FileBlobWriteRepository::swap_blob_hash`. Every content change goes
through it — REST `PUT /api/files/{id}/content`, the instant (by-hash)
replace, delta and chunked uploads, native WebDAV and NextCloud PUT,
WOPI `PutFile` and the markdown editor's saves. There is no second
place to forget.

The version row is inserted **in the same SQL statement** as the swap,
and it **takes over the blob reference** the file row held on the old
content. Nothing is released and re-taken, so there is no instant at
which the old content is unreferenced and could be reaped. The guards
are the swap's own:

| Case | Version kept? |
|---|---|
| Content changed | yes — the replaced bytes, their content clock and their author |
| Same bytes rewritten | no — nothing restorable changed; the caller's surplus reference is released as before |
| Lost compare-and-swap (`expected_hash`, `If-Match`) | no — nothing was written |
| `OXICLOUD_ENABLE_FILE_VERSIONS=false` | no — the old reference is released (upstream behaviour) |

The per-file cap (`OXICLOUD_FILE_VERSIONS_MAX_PER_FILE`) is applied in
that statement too, so a file never holds one version more than the cap.

## Storage: no bytes copied

`storage.file_versions` (migration `20261207000000_file_versions.sql`)
holds one row per version: `blob_hash`, `size`, `mime_type`, the content
clock and principal of the bytes while they were current
(`content_modified_at`, `content_modified_by`), and when and by whom they
were replaced (`superseded_at` — server clock, so a client-asserted
mtime cannot age a version out — and `superseded_by`).

- **References.** A version holds one reference on its manifest (or
  legacy blob), exactly like a file row. Deleting the row — explicitly,
  by retention, by quota pruning, or by cascade when its file is purged —
  runs `storage.decrement_blob_ref()`, the same trigger `storage.files`
  uses. `storage.file_versions` is a registered blob reference source
  (`FileVersionsReferenceSource`), so `dedup_gc`'s reap predicate and the
  consistency checks count it: a version is often the ONLY thing keeping
  its content alive.
- **Dedup.** Versions share content with files and with each other, so
  restoring an old version or saving the same bytes twice costs nothing.
  Thumbnails are content-keyed and come back with a restore for free
  (`docs/plan/derived-blobs.md` § Versioning).
- **Tenancy.** `tenant_id` with row-level security (`tenant_isolation`),
  and a composite foreign key `(file_id, tenant_id)` to `storage.files`:
  a version of another tenant's file is a constraint violation, not a
  policy question. The swap copies the tenant from the file row.

## Quota

**Versions count against quota** — the drive's `used_bytes` and, for a
personal drive, the owner's envelope. When a save pushes either over its
limit, the **oldest versions are pruned until it fits**. Decided by the
project owner on 2026-12-06, matching Nextcloud: history only ever
occupies free space, and a save is never refused because of history
alone. Pruning only ever deletes versions, never a file or its current
content.

- `storage.drive_stored_bytes` (view) is THE definition of what a drive
  stores: its files plus their versions. The `usage_reconcile` sweep and
  `drives_consistency` both read it.
- `storage.file_versions_settle(drive, delta)` applies a version-bytes
  delta to the drive and its personal owner, then prunes oldest-first
  while a cap is exceeded. The swap calls it after a version is kept; a
  version delete calls it with a negative delta.
- **The write gates count current content** (M2 phase B follow-up). The
  user-envelope and drive-cap gates that every write door calls
  (`StorageUsageService::eval_caps`) compare counters that include
  history. When one would refuse, it asks
  `storage.file_versions_room(drive, user, bytes)` whether the write fits
  beside the current content (the counter less the history it covers:
  the drive's, or that of the user's personal drives), and refuses only
  if it does not. The gate itself deletes nothing. Once the write has
  landed, the usage-delta hooks see the drive cap or the envelope
  exceeded and run `file_versions_settle(drive, 0)`, the same
  oldest-first pruning a save runs (the tenant gate works the same way).
  So a write refused by a later gate, or failing after the gate, costs
  no history; and a write into a drive that is not in the uploader's
  envelope (a shared drive) prunes none of the uploader's history.
  Before this, the rule held only after a save: a new upload, a growing
  save, a chunked session, WebDAV or Nextcloud PUT was refused (507)
  while history filled the quota.
- Counters are a cache, as before: a lost settle is a bounded drift that
  `usage_reconcile` corrects, never a failed save.
- The `file_versions_retention` job prunes again for any drive or
  envelope still over its quota — e.g. after an admin lowered a quota, or
  a file with history moved into a full drive (cross-drive moves charge
  the destination for the current content only; history follows on the
  next sweep).
- **Tenant quota (M2 phase B):** the same rule one level up. A tenant's
  quota counts its files plus its versions; once a write takes the tenant
  over, its oldest versions across all of its drives are pruned
  (`storage.tenant_quota_prune`), and the upload gate counts current
  content only. See [Storage Quotas](storage-quotas.md#tenant-quota).
- **Owner departure:** a handed-over drive keeps its history and moves
  it whole; the successor's quota must hold the versions too, because
  pruning them to make a handover fit would lose them. See
  [Owner Departure](owner-departure.md#quota).

## Retention

`file_versions_retention` runs hourly, once per tenant:

1. versions older than `OXICLOUD_FILE_VERSIONS_RETENTION_DAYS` (default
   365; 0 = no age limit);
2. versions beyond `OXICLOUD_FILE_VERSIONS_MAX_PER_FILE` (default 50;
   0 = no cap) — only matters after the cap is lowered;
3. quota pruning as above.

It is registered even with versioning switched off, so history recorded
before the switch still ages out. Bytes are freed later by `dedup_gc` →
`backend_reclaim`, after their grace period. Trigger parameters
`retention_days` and `max_per_file` override the configuration for one
run (`-1` = configured value).

Trashed files keep their history (it comes back with a restore from
trash) and it keeps counting, like the trashed file itself.

## API

| Method | Path | Needs on the file |
|---|---|---|
| GET | `/api/files/{id}/versions` | Read |
| GET | `/api/files/{id}/versions/{version_id}/content` | Read |
| POST | `/api/files/{id}/versions/{version_id}/restore` | Update |
| DELETE | `/api/files/{id}/versions/{version_id}` | Update |

- The grant is the file's (`FileVersionService`). A version id is only
  ever looked up **together with its file id**, so authorizing the file
  authorizes the version; a version id from another file — or another
  tenant — answers 404, like one that does not exist.
- A stranger gets 404 on all four (anti-enumeration); a viewer gets 403
  on restore and delete.
- Download is always an attachment, with `ETag` and `X-Content-Hash`
  set to the version's BLAKE3.
- **Restore** takes a reference on the version's content and hands it to
  the ordinary content-update path. A restore is therefore a normal save:
  the current content becomes a version, growth is quota-checked, caches
  are invalidated, sync clients see a new etag — and the file keeps its
  id, so every grant and share on it survives. The restored version stays
  in the list. Audit: `file_versions.restored`, `file_versions.deleted`,
  `file_versions.pruned_for_quota`, `file_versions.retention_sweep`.
- Not visitor-reachable: a share link opens the current content only.
- Mounted only when versioning is on (`routes.rs`); off is a 404.

## NextCloud clients

`/remote.php/dav/versions/{user}/…` is the same history for NextCloud
clients (`interfaces/nextcloud/versions_handler.rs`; M2 phase E). Same
service calls, so the same permissions: Read to list and download, Update
to restore. `files.versioning` in the capabilities says whether it is on.

| Request | Answer |
|---|---|
| `PROPFIND versions/{fileid}` | 207: the collection, then its versions, newest first. `Depth: 0` the collection only |
| `GET`, `HEAD versions/{fileid}/{name}` | the version's bytes, as an attachment |
| `MOVE`, `COPY versions/{fileid}/{name}` with `Destination: …/versions/{user}/restore/{anything}` | restores it: 201. A WebDAV lock on the file refuses it (423) |
| other methods | 405: labels and deletion are offered over REST only |
| an id or name that is not there, or not the caller's to read | 404, one body for all of them; audit `nc.object_rejected` |

A version is named by the modification time of its content in Unix
seconds, because clients display the name as a date and the Android
client rebuilds the URL from `getlastmodified`. When two versions of a
file share a second, each gets `{seconds}-{first 8 of its id}` and the
bare name is 404: guessing which one was meant could restore the wrong
bytes.

## Not yet

- No web UI panel.
- No per-tenant retention override; the configuration is instance-wide.
- No Range requests on version downloads.

## Tests

| What | Where |
|---|---|
| Version row written in the swap; same-content, lost CAS and policy-off keep none; per-file cap; cascade on delete | `file_blob_write_repository.rs` (`--features integration_tests`) |
| API contract, byte-exact download, restore keeps id and grants, Read vs Update, cross-file version ids | `tests/api/file_versions.hurl` |
| Versions count against quota and are pruned oldest-first; reconcile sweep counts history | `tests/api/file_versions_quota.hurl` |
| The drive and user gates count current content: each write door (REST upload, content replace, REST chunked, WebDAV PUT, Nextcloud PUT, Nextcloud chunked) is admitted while history fills the quota, history gives way oldest first after it, a write current content cannot fit is still 507 and costs no history; same for a shared drive's cap | `tests/api/file_versions_quota_gates.hurl`; SQL in `version_room_integration_tests` (`storage_usage_service.rs`) |
| Tenant isolation of history, per-tenant references | `tests/multitenant/12_versions.hurl` + checks in `tests/multitenant/run.sh` |
| Every table tenant-scoped or a listed platform table; every FK between tenant tables carries the tenant | `tests/multi_tenant_db_isolation.rs` § 8–9 |
