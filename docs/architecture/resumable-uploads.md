# Resumable Uploads (tus) and Conflict Handling

Multi-tenant fork, M2 phase D. Decisions and rejected alternatives:
[`../plan/multi-tenant-m2.md`](../plan/multi-tenant-m2.md) § Phase D.

OxiCloud speaks [tus 1.0.0](https://tus.io/protocols/resumable-upload) at
`/api/uploads/tus`. A client creates an upload, sends its bytes in as
many requests as it needs, and after any interruption asks the server
where to continue. The request that delivers the last byte stores the
file through the same write path as every other upload door, so
versions, quotas, deduplication and the tenant's blob namespace apply
unchanged.

The second half of this page is the conflict rules: what happens when
the name is taken, or the file changed while the client was working, on
the tus door and on the REST and WebDAV doors.

The defaults follow OpenCloud (decision: Coleman, 2026-12-07, "match
OpenCloud defaults"). [OpenCloud parity](#opencloud-parity) lists each
one, and [Large files and video](#large-files-and-video) says what a
multi-gigabyte upload needs from the rest of the installation.

## The rules

1. **An upload belongs to its creator, in the tenant it was created
   in.** Anyone else gets the 404 of an id that does not exist, on every
   verb. The real reason goes to the audit log.
2. **The offset a client is told is durable.** A part is fsynced before
   the database row may count it, and the row moves only by a
   conditional `UPDATE` on the offset it had. Two requests for the same
   offset cannot both be accepted, and a restart loses nothing a client
   was told is stored.
3. **Permission and quota are checked twice:** when the upload is
   created, and again when it completes. A grant revoked or a quota
   filled while the bytes travelled is a refusal at completion.
4. **A refused completion keeps the bytes.** The client retries with an
   empty `PATCH`, optionally naming a conflict rule.
5. **Unfinished uploads are bounded in time**: 24 hours from creation.
   Size is bounded by the storage quotas, and by nothing else unless
   the operator sets a cap.
6. **Nothing is lost by an overwrite.** A taken name becomes a new
   version of that file (the old content is kept as a version) unless
   the client asked for `fail` or `rename`; a file that changed since
   the client's base is 412 unless the client asked for a conflicted
   copy.
7. **Administrators can see and remove unfinished uploads of their
   tenant, never continue them.**

## Protocol

Extensions: `creation`, `creation-with-upload`, `expiration`,
`termination`, `checksum`. Not offered: `concatenation`,
`creation-defer-length` (a request with `Upload-Defer-Length` is 400).

| Request | Purpose |
|---|---|
| `OPTIONS /api/uploads/tus` | Capabilities: `Tus-Version`, `Tus-Extension`, `Tus-Checksum-Algorithm`; `Tus-Max-Size` only when the operator set a cap |
| `POST /api/uploads/tus` | Create. With `Content-Type: application/offset+octet-stream` and a body, also the first bytes |
| `HEAD /api/uploads/tus/{id}` | `Upload-Offset` to continue from |
| `PATCH /api/uploads/tus/{id}` | Append at `Upload-Offset` |
| `DELETE /api/uploads/tus/{id}` | Cancel and free the bytes |

Every request but `OPTIONS` carries `Tus-Resumable: 1.0.0`, and every
response carries it back. All five need a signed-in session with the
`files` scope (`files:rw`; `files:ro` for `OPTIONS`). Share-link
visitors and upload-only drops cannot use this endpoint.

### Upload-Metadata

Comma-separated `key base64(value)` pairs, at most 8 KiB.

| Key | Meaning |
|---|---|
| `filename` (or `name`) | Name of the new file. Required with `folder_id` |
| `folder_id` | Create a new file in this folder |
| `file_id` | Store the upload as new content of this file. Exactly one of `folder_id` and `file_id` |
| `filetype` (or `type`, `content_type`, `mime_type`) | MIME type; verified against the content like any upload |
| `mtime` | The file's modification time on the client, Unix time in **seconds** (a decimal fraction is accepted), as OpenCloud's clients send it |
| `source_modified_at` | The same, in epoch **milliseconds**. Wins when both are given |
| `checksum` | `<algorithm> <hex digest>` of the **whole file**, e.g. `sha1 4402…`, as OpenCloud's clients send it (`SHA1:<hex>` is accepted too). Algorithms as in [Checksums](#checksums). Verified when the upload completes |
| `on_conflict` | `replace` (default), `rename` or `fail`: see [conflicts](#conflict-handling). `folder_id` uploads only |
| `base_hash` | Content hash the client started from. `file_id` uploads only. An `If-Match` header on the creating request means the same |
| `on_stale` | `fail` (default) or `conflicted_copy`. `file_id` uploads only |

### Status codes

| Status | When | Extra headers |
|---|---|---|
| 201 | Upload created | `Location`, `Upload-Offset`, `Upload-Expires` |
| 204 | Bytes stored (`PATCH`), or upload removed (`DELETE`), or capabilities (`OPTIONS`) | `Upload-Offset`, `Upload-Expires` |
| 200 | `HEAD` | `Upload-Offset`, `Upload-Length`, `Upload-Metadata`, `Upload-Expires`, `Cache-Control: no-store` |
| 400 | Missing or malformed header or metadata; unsupported checksum algorithm (with `Tus-Checksum-Algorithm`); a body that ended early (what arrived is kept) | |
| 404 | Unknown upload, someone else's upload, another tenant's upload, or a target folder or file the caller cannot write | |
| 409 | `Upload-Offset` is not the upload's offset; or the name is taken and the client asked for `fail` | `Upload-Offset` (the real one) |
| 410 | The upload has expired | |
| 412 | `Tus-Resumable` missing or not `1.0.0` (with `Tus-Version`); or the file changed since `base_hash` | |
| 413 | A body longer than the upload has room for; or, when the operator set a cap, `Upload-Length` above it | `Tus-Max-Size` (with a cap) |
| 415 | `PATCH` without `Content-Type: application/offset+octet-stream` | |
| 423 | Another request is completing this upload right now | `Retry-After: 5` |
| 460 | `Upload-Checksum` does not match the body: the body is discarded. Or the `checksum` given in the metadata does not match the whole file: the upload is discarded | |
| 507 | A storage quota is exceeded (or, when the operator set one, a budget for unfinished uploads) | |

OxiCloud's own response headers:

| Header | On | Value |
|---|---|---|
| `X-OxiCloud-Upload-State` | every response about an upload | `active`, `completing`, `completed` |
| `X-OxiCloud-File-Id` | once completed | id of the stored file |
| `X-OxiCloud-Save-Kind` | the completing response | `created`, `renamed`, `updated`, `conflicted_copy` |
| `X-OxiCloud-Content-Hash` | the completing response | BLAKE3 of the stored content |
| `OC-FileId` | the completing response | id of the stored file (the header OpenCloud's clients read) |
| `ETag` | the completing response | the stored file's ETag, quoted |

Request headers `X-OxiCloud-On-Conflict` and `X-OxiCloud-On-Stale` on a
`PATCH` replace the rule given at creation. They exist for the retry of
a refused completion.

### Checksums

`Upload-Checksum: <algorithm> <base64 digest>` on a request with a body.
Algorithms: `sha1`, `sha256`, `md5`, `blake3`, `adler32` (the three
OpenCloud's clients use are `sha1`, `md5` and `adler32`). The digest
covers that request's body. On a mismatch the body is discarded, the offset does not
move, and the answer is 460. A body that was cut off cannot be verified
against a digest of the whole body, so it is discarded too (the same
request without a checksum keeps what arrived).

A checksum of the **whole file** can be given once, in the metadata key
`checksum`. It is computed while the parts are assembled, at no extra
read. If it does not match, nothing is stored, the upload and its bytes
are removed, and the answer is 460 (audit `tus.completion_rejected`,
reason `checksum_mismatch`): the client's copy and the bytes that
arrived differ, so there is nothing worth resuming. A malformed value
or an unknown algorithm is 400 when the upload is created.

The stored file's own integrity does not rest on either: every
completed upload is re-hashed (BLAKE3) as it is written to the blob
store, and each part's size is checked against the row before assembly.

### Completion

The request that brings the offset to `Upload-Length` assembles the
parts, stores the file and answers with `X-OxiCloud-File-Id`. The work
runs detached from the request, so a client that hangs up at that
moment does not leave the upload half-finished.

- A completed upload stays for its creator until it expires: `HEAD`
  answers with the file id, and a repeated final `PATCH` answers 204
  with the same file. A client that lost the last response finds its
  file instead of uploading again.
- If the completing request died before storing (server restart), the
  next `HEAD` or empty `PATCH` finishes the job.
- If it died after the file was written but before the upload row
  recorded it, the next attempt recognises the file it left (same
  folder, same content, same creator, written since the claim) and
  adopts it. One upload does not become two files.
- Two requests completing at once: one holds the claim, the other gets
  423. A running completion renews its claim every minute, however
  long the assembly takes, so a client asking again keeps getting 423
  until the file is stored. A claim that has not been renewed for 15
  minutes belongs to a dead request and can be taken. The claim is
  re-checked right before the write, so a request that did lose its
  claim writes nothing.

`Upload-Length: 0` is complete when created.

## tus on the WebDAV path

M2 phase E, `interfaces/nextcloud/tus_handler.rs`. The capabilities
document tells clients that tus is available, and a client of the
ownCloud and OpenCloud family then `POST`s its uploads to the WebDAV
folder it is syncing. Advertising without answering there would have
broken those clients, so the two came together. Nextcloud's own clients
ignore the key and keep using their chunked protocol.

| Request | Meaning |
|---|---|
| `POST /remote.php/dav/files/{user}/{folder}/` with `Tus-Resumable` | create an upload in that folder |
| `HEAD`, `PATCH`, `DELETE /remote.php/dav/uploads/{user}/tus/{id}` | the upload itself (the `Location` of the `POST`) |

It is the door described on this page under another address: same store,
limits, quotas, completion and access rules. The differences follow from
the URL:

- The URL names the folder. `folder_id` and `file_id` in
  `Upload-Metadata` are refused (400).
- WebDAV's preconditions hold as they do for a `PUT`: `If-Match` and
  `If` take the WebDAV ETag (412), `If-None-Match: *` asks for a free name
  (412), and a lock on the target refuses the creation without its token
  (423). A matched `If-Match` becomes the upload's base hash, compared
  again in the statement that writes.
- The lock is looked at again on every `PATCH`, because an upload can be
  open for a day. A refused `PATCH` (423) stores nothing: the same request
  succeeds once the lock is gone.
- The completing response carries `OC-FileId` as `PROPFIND` reports it
  (`oc:id`) and `OC-ETag`.
- A `POST` without `Tus-Resumable` is 405, as before.

## Access

| Caller | Result |
|---|---|
| The creator, in the upload's tenant | Served |
| Another user of the same tenant, any role | 404; audit reason `not_creator` |
| A user of another tenant (on that tenant's hostname) | 404; audit reason `upload_of_other_tenant` |
| Unknown or malformed id | 404; audit reason `unknown_upload` |
| The creator after expiry | 410; audit reason `expired` |
| A session of another tenant on this hostname | 401, before the tus handler (M1 credential rule) |

All of these are the audit event `tus.access_rejected`. The cross-tenant
lookup that tells `upload_of_other_tenant` from `unknown_upload` runs
after the answer is decided and outside the request, so the two cannot
be told apart by timing.

Creating an upload needs `Create` on the folder (`folder_id`) or
`Update` on the file (`file_id`); a target the caller cannot write is
the 404 of a target that does not exist (`authz.denied`). The check
runs again at completion, by then against the current grants. Being the
creator is not a grant: it only lets the same user continue.

### Administrators

A tenant's administrators can list and remove its unfinished uploads,
every user's. This is OpenCloud's `storage-users uploads sessions`
(list, `--expired`, `--clean`) as an API, scoped to the caller's tenant.

| Request | Result |
|---|---|
| `GET /api/admin/tenant/uploads?expired=true\|false&after=<id>&limit=<n>` | Unfinished uploads in id order: id, user, filename, target, length, offset, state, created, expires, expired. `next_after` continues the list |
| `DELETE /api/admin/tenant/uploads/{id}` | Removes one, bytes first, then the record: 204. Unknown id, another tenant's id, or a completed upload: 404. Being completed right now: 423 |
| `DELETE /api/admin/tenant/uploads?expired=true` | Removes every expired upload now, without waiting for the job: `{removed, failed}`. Without `expired=true`: 400 |

- The role check is in the service (`AdminCallerPort`), on top of the
  `/api/admin` route policy. A non-administrator gets 403 on all three.
- The routes are admitted on every tenant's hostname
  (`/api/admin/tenant/*`); row-level security keeps every other
  tenant's uploads out of the list and makes their ids 404.
- An administrator **cannot continue** an upload: `HEAD` and `PATCH` on
  the tus door stay creator-only (404). They can end it, not write
  into a user's file under that user's name.
- Audit: `tus.admin_upload_removed` (reason `expired` or `unfinished`),
  `tus.admin_remove_rejected` (`already_completed`, `completing`),
  `tus.upload_expired` with reason `cleared_by_admin` for each upload a
  bulk clean removes, `tus.upload_expiry_failed` for one it could not,
  and one `tus.admin_expired_cleared` (`ok` or `partial`) per bulk
  clean. An id that is unknown or another tenant's is
  `tus.access_rejected` like on the tus door.

Other refusals and their audit lines:

| Event | Reasons |
|---|---|
| `tus.create_rejected` | `above_max_size`, `name_taken`, `base_version_changed`, `user_inflight_budget_exceeded`, `tenant_inflight_budget_exceeded`, `external_mount_target` |
| `tus.append_rejected` | `checksum_mismatch`, `checksum_unverifiable_body_cut_off`, `body_rejected`, `too_many_parts` |
| `tus.completion_rejected` | the refusal's kind (name taken, stale base, quota, permission) |
| `tus.completion_retaken` | `stale_completion_claim` (a dead request's claim was taken over) |
| `tus.upload_expired`, `tus.orphan_bytes_removed`, `tus.upload_expiry_failed` | the cleanup job |

## Storage and tenant isolation

**State** is one row per upload in `storage.resumable_uploads`: tenant,
creator, target, rules, declared length, offset, the ordered list of
parts with their sizes, state, expiry. The table has row-level security
on `tenant_id` like every tenant table, and a composite foreign key to
the creating user in the same tenant. It is covered by
`tests/multi_tenant_db_isolation.rs`.

**Bytes** of an unfinished upload are local scratch files, one
directory per upload and one file per accepted request:

- default tenant: `<OXICLOUD_CHUNK_DIR or <storage>/.uploads>/tus/<upload id>/`
- any other tenant: `<storage>/.tenants/<tenant id>/.uploads/tus/<upload id>/`

The second is inside the tenant's own storage root, beside its
`.blobs/`. With no tenant in scope there is no directory and the call
fails. Once an upload completes, its content is in the tenant's blob
namespace like any other file and the directory is removed.

These files are scratch in the sense of `src/AGENTS.md` § Storage
backend access: losing the local disk loses unfinished uploads, whose
clients start again, and nothing a user has stored. Place
`OXICLOUD_CHUNK_DIR` on real disk, as for chunked uploads.

In a multi-instance deployment the upload directory must be shared, or
requests for one upload must reach the instance that holds its parts.
The database state is already shared.

## Limits and quotas

| Bound | Default | Setting |
|---|---|---|
| Largest upload | no cap (the quotas decide) | `OXICLOUD_TUS_MAX_UPLOAD_SIZE` (bytes; `0` = no cap). With a cap, `Tus-Max-Size` is sent and a larger `Upload-Length` is 413 |
| Declared bytes of one user's unfinished uploads | no cap | `OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_USER` (`0` = none) |
| Declared bytes of one tenant's unfinished uploads | no cap | `OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_TENANT` (`0` = none) |
| Lifetime of an unfinished upload | 24 h from its creation | `OXICLOUD_TUS_UPLOAD_TTL_SECS` |
| Requests (parts) per upload | 100,000 | not configurable |
| `Upload-Metadata` | 8 KiB | not configurable |

**What bounds an upload by default is the storage quota and the 24
hours**, as in OpenCloud. The resumable door no longer shares
`OXICLOUD_MAX_UPLOAD_SIZE` (10 GB) with the other doors.

**The one size bound that is not a quota** is the number of requests:
100,000 per upload (400, audit reason `too_many_parts`, on the request
after the last allowed one; the bytes already stored stay). At the
10 MB pieces OpenCloud's clients send that is **1 TB** per file; at
5 MiB pieces 488 GiB. The upload's row holds one entry per request, so
this number bounds the row. A client sending tiny pieces reaches it
sooner; a client may send much larger pieces, or the whole file in one
request.

**What the missing caps mean.** Before this change one user could tie
up at most 20 GiB of disk with uploads they never finish, and one
tenant 100 GiB. Now an account can start uploads up to its quota in
*declared* size, each for 24 hours, and unfinished bytes do not count
against the quota while they wait. On a disk shared by several tenants
an operator who wants the old protection sets the two budgets again.
They count **declared** lengths (`Upload-Length`) of uploads that are
neither finished nor expired; the check and the insert run under one
lock per user (and per tenant), so parallel creations cannot each see
room; a new upload over a budget is 507.

**Storage quotas** (user, drive, tenant) are checked for the declared
length when the upload is created, so a file that cannot fit is refused
before it is sent, and enforced again when it completes, by the same
check and the same write as every other upload. For a `file_id` upload
only the growth over the current content is asked for. As with any
save, old versions are pruned before a save is refused for quota
([File Versions](file-versions.md)). Unfinished bytes do not count
against storage quotas; the budgets above bound them instead.

### Expiry

`Upload-Expires` is set when the upload is created and **does not
move**: an upload has 24 hours in total, however active it is. Past it
the upload answers 410 at once: the row decides, not a cleanup job. A
client that needs longer for one file needs a higher
`OXICLOUD_TUS_UPLOAD_TTL_SECS`.

Expired uploads are **removed automatically** (confirmed by Coleman,
2026-12-07: "Delete expired uploads automatically"). This is the one
deliberate difference from OpenCloud here, which keeps expired uploads
until an administrator runs the clean command. Administrators can also
clear them at once ([Administrators](#administrators)).

The `resumable_uploads_expiry` job (every 15 minutes, per tenant) then
removes the bytes and the row of each expired upload, in that order, so
a failure can never leave bytes that no row points at. It also removes
upload directories older than one hour that no row accounts for, and
Nextcloud chunk sessions nobody has written to for 24 hours (they have no
row; a client that gives up sends no `DELETE`).

If bytes cannot be removed, the row is **kept** and the run ends
*paused* with the reason `partial_bytes_unlink_failed` and a cursor
just before the first upload it could not clean; it does not report
success. Resuming continues there. Completed uploads expire the same
way: only the record is removed, never the file.

## Conflict handling

Two different situations, two rules. The REST and WebDAV doors keep the
defaults they had before this phase; the alternatives are opt-in per
request. The tus door follows OpenCloud.

### Creating a file whose name is taken: `on_conflict`

| Value | Result |
|---|---|
| `replace` (tus default) | Stored as new content of the file holding the name. The file keeps its id; its previous content becomes a version ([File Versions](file-versions.md)). Needs `Update` on that file, not only `Create` on the folder; without it the upload is refused when created |
| `rename` | Stored under the first free sibling name: `report (2).pdf` |
| `fail` (default on the REST doors) | 409. Nothing is written |

`replace` only ever replaces a **file**. A folder of that name is left
exactly as it is: OxiCloud lets a file and a folder share a name (on
every upload door, before this phase too), so the upload is stored as a
file beside the folder. OpenCloud does not allow the two to share a
name; that is a property of the name rules, not of this door, and is
not changed here.

With versions switched off (`OXICLOUD_ENABLE_FILE_VERSIONS=false`, not
the default) a replace overwrites: the old content is gone. The tus
default is safe because versions are on by default.

All create doors resolve the name in one place
(`FileUploadService::save_new_file_resolving`), under the database's
unique name constraint, so two uploads racing for one name cannot both
win it: with `fail` one gets 409, with `rename` they get different
names, with `replace` they become two successive versions of one file.

On the REST doors (not tus), re-uploading **identical** content under
the same name with `fail` is not a conflict: the door answers with the
file that is already there. This was so before this phase.

### Updating a file that has changed: base hash and `on_stale`

The client says which content it started from (`base_hash`,
`expected_hash` or `If-Match`, depending on the door). If the file's
content is no longer that:

| Value | Result |
|---|---|
| `fail` | 412. The file is untouched |
| `conflicted_copy` | The upload is stored **next to** the file as `<name> (conflicted copy <YYYY-MM-DD> <user>).<ext>`, e.g. `report (conflicted copy 2026-12-06 dana).pdf`. The file is untouched. The answer names the new file (201) |

The comparison and the write are one conditional statement on the file
row, so of two writers holding the same base, exactly one updates the
file; the other gets 412 or a copy. The date is the server's (UTC); the
user is the writer's username with characters unsafe in file names
removed; a second copy the same day gets ` (2)`. A conflicted copy
needs `Update` on the file, `Create` in its folder and room in the
quotas; when one of those is missing the answer is the ordinary 412
(audit `file.conflicted_copy_refused`). A copy that is kept is audited
as `file.conflicted_copy_saved`.

Without a base hash an update is unconditional, as before: last writer
wins, and the replaced content is kept as a version.

### Each door

| Door | Name taken (default) | Options | File changed (default) | Options |
|---|---|---|---|---|
| tus, `folder_id` | new version, `replace` | `on_conflict` metadata: `rename`, `fail`; `X-OxiCloud-On-Conflict` on retry | | |
| tus, `file_id` | | | 412 when `base_hash` / `If-Match` was given | `on_stale` metadata; `X-OxiCloud-On-Stale` on retry |
| `POST /api/files/upload` | 409 `fail` | field `on_conflict`: `rename`, `replace` | | |
| `POST /api/files/by-hash`, `POST /api/files/delta/commit` | 409 `fail` | JSON `on_conflict`: `rename`, `replace` | 412 with `expected_hash` (when updating a file) | |
| `PUT /api/files/{id}/content` | | | 412 with `expected_hash` / `If-Match` | field `on_stale` or header `X-OxiCloud-On-Stale`: `conflicted_copy` (201, `X-OxiCloud-Save-Kind`) |
| `PUT /webdav/...`, `PUT /remote.php/dav/files/...` | overwrite (WebDAV semantics) | | 412 with `If-Match` | header `X-OxiCloud-On-Stale: conflicted_copy` (201, `ETag` of the copy, `X-OxiCloud-File-Id`, `X-OxiCloud-Save-Kind`) |
| Chunked `/api/uploads`, Nextcloud chunking, drops | unchanged | | unchanged | |

On the tus door the name is checked twice. At creation, so a client
that asked for `fail` learns of a taken name before sending gigabytes
(409, no upload is created; here identical content is not known yet, so
any file of that name counts), and a client replacing a file it may not
update is refused at once. And at completion, where the rule is applied for real,
because the name can be taken while the upload is in flight. A base
that is already stale is likewise refused at creation (412).

## OpenCloud parity

Decision: Coleman, 2026-12-07, "I want the same as when OpenCloud
uses". The OpenCloud column is OpenCloud 9.1.1 as documented at
docs.opencloud.eu (storage-users and frontend services); it was read
from the documentation, not measured against a running OpenCloud.

| Setting | OpenCloud | OxiCloud | Same? |
|---|---|---|---|
| Lifetime of an unfinished upload | 24 h from the start of the upload (`STORAGE_USERS_UPLOAD_EXPIRATION` = 86400) | 24 h from creation, not extended by activity (`OXICLOUD_TUS_UPLOAD_TTL_SECS`) | Same |
| Largest upload | no limit of its own; the space quota decides | no cap; quotas decide (`OXICLOUD_TUS_MAX_UPLOAD_SIZE`, `0`) | Same. One bound remains: 100,000 requests per upload, 1 TB at 10 MB pieces |
| `Tus-Max-Size` | not sent | not sent unless a cap is set | Same |
| Limit on unfinished uploads per user / per tenant | none | none (`OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_USER`, `..._PER_TENANT`, `0`) | Same. The two settings remain for operators who want a bound |
| Quota | checked for the upload | checked when the upload is created and again when it completes | Same in effect |
| Name already taken | the upload becomes a new version of the file | `replace` by default: new version, old content kept as a version; `rename` and `fail` per upload | Same by default. Needs `Update` on the existing file |
| A folder has that name | refused | the file is stored beside the folder; the folder is untouched | **Different.** OxiCloud lets a file and a folder share a name on every door; not changed here |
| Client's copy is stale (`If-Match` / base hash) | 412 | 412; `on_stale=conflicted_copy` per upload | Same. The server-made conflicted copy is an addition |
| Expired uploads | kept until an administrator runs `uploads sessions --clean` | removed by a job every 15 minutes | **Different on purpose** (Coleman, 2026-12-07: "Delete expired uploads automatically") |
| Administrators | CLI: list sessions, filter expired, clean | API, per tenant: list, filter expired, remove one, clear expired ([Administrators](#administrators)) | Same abilities; an API instead of a CLI, and scoped to the tenant |
| Who can continue an upload | the user who started it | the user who started it | Same |
| Checksums | `Upload-Checksum` with `sha1`, `md5`, `adler32`; `checksum` in the metadata | the same three plus `sha256` and `blake3`; `checksum` in the metadata, verified at completion | Same, with two more algorithms |
| Metadata keys | `filename`, `mtime` (Unix seconds), `checksum`, and a target directory | `filename`, `mtime` (Unix seconds), `checksum`; the target is `folder_id` or `file_id` | Same keys for name, time and checksum. **Different** target: an id, not a path |
| Headers on completion | `OC-FileId`, `ETag` | `OC-FileId`, `ETag`, and the `X-OxiCloud-*` headers | Same |
| Piece size | clients send 10 MB pieces (`max_chunk_size` 10000000) | any size; the web app sends 10 MB | Same in practice |
| Telling clients about tus | capabilities document (`files.tus_support`: `version` and `resumable` 1.0.0, `extension`, `max_chunk_size` 10000000, `http_method_override` empty) | the same keys and values; `extension` lists what OxiCloud offers (`creation,creation-with-upload,expiration,termination,checksum`) | Same |
| Endpoint | a `POST` to the WebDAV folder URL | the same on `/remote.php/dav/files/{user}/…`, and `/api/uploads/tus` | Same; OpenCloud's `/dav/spaces/…` URLs are not served |

## Large files and video

Decision: Coleman, 2026-12-07, "I may upload video files so let's make
it more like OpenCloud". This section is what a multi-gigabyte file
meets on its way in and out, and what an operator has to set.

### What to use

**Use the resumable door** (`/api/uploads/tus`; the web app does so by
itself for files of 100 MiB and more). It has no size cap, survives a
dropped connection, a closed laptop and a server restart, and needs
only small requests to pass a reverse proxy.

### Every limit on the way in

| Door | Size limit | Why | Resumable |
|---|---|---|---|
| tus `/api/uploads/tus` | none by default (`OXICLOUD_TUS_MAX_UPLOAD_SIZE`); 100,000 requests per upload | streamed to disk piece by piece | yes |
| WebDAV `PUT /webdav/...`, Nextcloud `PUT /remote.php/dav/files/...` | none by default since 2026-12-07 (`OXICLOUD_DIRECT_PUT_MAX_BYTES`, was 1 GiB) | streamed to disk | no: a dropped connection starts over |
| Nextcloud chunked upload (`/remote.php/dav/uploads/...`) | none for the file; 100 MB per chunk (`OXICLOUD_CHUNK_MAX_BYTES`) | streamed to disk | per chunk |
| REST multipart `POST /api/files/upload`, `PUT /api/files/{id}/content` | **10 GiB per request, kept** (fixed in `routes.rs` / `main.rs`) | The limit is the router's body limit, shared with endpoints that read their body into memory. One request of that size cannot be resumed, so raising it would invite uploads that fail late. Large files belong on tus | no |
| REST chunked `POST /api/uploads` (deprecated) | **10 GB, kept** (`OXICLOUD_MAX_UPLOAD_SIZE`, configurable) | superseded by tus; the setting can be raised | per chunk |
| Delta upload `/api/files/delta/*` (web app, files of 8 MiB to 100 MiB) | **10 GB, kept** (`OXICLOUD_MAX_UPLOAD_SIZE`) | the commit request carries the whole chunk list in memory | no |
| Upload-only drops, share links | the link's own per-file limit (100 MiB by default) | anonymous visitors | no |
| WOPI (office documents) | none | streamed | no |

Nothing on the way in holds a whole file in memory; every size is a
64-bit number in the database and in the code.

**The storage quota is the limit that will be met first.** New accounts
and new shared drives get **10 GiB**
(`OXICLOUD_DEFAULT_USER_QUOTA_BYTES`, `OXICLOUD_DEFAULT_ADMIN_QUOTA_BYTES`,
`OXICLOUD_DEFAULT_SHARED_DRIVE_QUOTA_BYTES`; `0` = unlimited; they
apply to accounts created afterwards). A 12 GiB video is refused with
507 on every door until the account's quota is raised (admin panel, or
`PUT /api/admin/users/{id}/quota`). The quotas were not changed: they
are the bound OpenCloud relies on too.

There are no request timeouts and no rate limits on the tus door. The
access token lives one hour (`OXICLOUD_ACCESS_TOKEN_EXPIRY_SECS`); a
client has to refresh it during a longer upload, as the web app does.
An upload has 24 hours in total (`OXICLOUD_TUS_UPLOAD_TTL_SECS`).

### Measured

`tests/large-file/run.sh`, 2026-12-07, NexusNode01 (WSL 2, ext4 on SSD,
PostgreSQL in Docker, optimised build, client and server on one
machine, so the network is not in these numbers):

| What | Result |
|---|---|
| File | 12 GiB (12,884,901,888 bytes) of incompressible data dressed as an MP4 with its index (`moov`) at the end, above the old 10 GB limit; tuspy 1.1.0, 10 MB pieces (1,289 requests) |
| Interruption 1: client killed (SIGKILL) at 3.23 GB | a new client process resumed from the server's offset |
| Interruption 2: server killed (SIGKILL) at 7.12 GB | restarted; it reported 7,125,983,136, every byte it had acknowledged and more; the client carried on |
| Upload, both interruptions included | 58.9 s; a 10 MB piece took 21 ms (median) |
| Completion (assembling and hashing 12 GiB inside the last request) | 26.6 s |
| Download, compared by BLAKE3 | identical; 38.0 s |
| Range requests: 8 MiB from the middle, the last 5 MB, the last 64 KiB | 206, exact `Content-Range`, identical bytes; 0.1 s or less each |
| Replacing it with another 12 GiB file (default `replace`) | 53.2 s; same file id; the old content downloadable as a version, identical by BLAKE3 |
| Completion cut by a 5 s client timeout | the server finished on its own (about 26 s); the client asked again (423 while it worked, 22 times) and got the file. One file, not two |
| Server memory (peak resident, both server processes) | 373 MiB, against 152 MiB idle (383 and 341 MiB in earlier runs). The same script with a 1 GiB file peaked at 388 MiB on a debug build: memory does not grow with the file |
| Capture date of both videos (background step after the upload) | stored, read from the `moov` atom at the end of each file; it was there by the time the download check had finished |
| Temp directory (`OXICLOUD_TEMP_DIR`), sampled five times a second for the whole run | peak 4 kB (an empty directory). Before this change the step copied each 12 GiB video there |
| Left behind | no unfinished upload directory, no temp file; 24 GiB stored (the file and its one version) |

**Completion takes about 2.2 s per GiB on this machine** and happens
inside the request that delivers the last piece. On slower disks, or
with files of 50 GiB and more, that request can outlast a client's or a
proxy's timeout. That is safe: the work is detached from the request,
a second completion cannot start while the first runs (423), and
asking again (`HEAD`, or an empty `PATCH` at the final offset) returns
the stored file. The web app's uploader does exactly that.

### Playing a video: Range requests

`GET /api/files/{id}` answers `Range` requests with 206,
`Content-Range` and `Accept-Ranges: bytes`, so a player can seek and
can read an index stored at the end of the file. Files of 10 MiB and
more are streamed from their chunks; a seek does not read the bytes
before it. Only the first range of a multi-range request is served.
Pinned in the default suite by `tests/api/tus_resume_check.sh` part D
(a 12 MiB file) and measured on 12 GiB above.

### After the upload: thumbnails and metadata

Both run in the background after the upload has been answered; neither
delays or can fail an upload, and neither loads a file into memory.

- **Capture date** (the photos timeline): read straight from the blob
  store in ranges, **without copying the video anywhere**. The parser
  asks for the index atom (`moov`), which a camera writes at the END of
  the file and a "fast start" re-mux at the start; either way a few
  blocks of 1 MiB are fetched, at most 4 MiB is held in memory, and
  nothing is written to `OXICLOUD_TEMP_DIR`. The cost does not depend on
  the size of the video. `OXICLOUD_TEMP_DIR` needs no room for videos.
  (`BlobSeekReader`, `src/infrastructure/services/blob_seek_reader.rs`.)
  The same reader serves the creation date of office documents and PDFs
  and the tags of audio files; an audio file is read through once for
  its duration, block by block.
- **Photos** are read into memory for EXIF, as before, up to 256 MiB;
  something larger with an image type gets its capture date and GPS
  from the ranged reader and no camera or dimension data.
- **Video thumbnails** are skipped for files above 2048 MB
  (`OXICLOUD_VIDEO_THUMBNAIL_MAX_MB`): a larger video shows the generic
  icon. The limit stays, for a reason the capture date does not share:
  ffmpeg decodes a frame from a local file, so the video is first
  copied next to the thumbnails on the STORAGE disk (not the temp
  directory), and the copy is removed afterwards. Raising the setting
  buys thumbnails for larger videos at the price of that copy: free
  disk of the video's size, once per upload.
- **Search indexing** skips content above 32 MiB.
- **The content rescan job** (an administrator's repair job, not part of
  an upload) copies a file of an ambiguous container type to
  `OXICLOUD_TEMP_DIR` for ffprobe, up to 512 MiB; larger files are
  retyped without that probe.

Measured in the 12 GiB run above: both videos (index at the end) got
their capture date, and the temp directory, sampled five times a
second for the whole run, never held more than 4 kB (the script fails
above 64 MiB). Pinned by
`a_huge_video_is_probed_by_reading_a_few_kilobytes` (a 12 GiB video
that exists only as its atoms: at most 64 KiB read, index at either
end), `a_stored_video_is_dated_by_fetching_its_ends_only` (a chunked
blob, plain and encrypted: at most 3 MiB fetched) and
`seek_reader_serves_ranges_of_a_cdc_blob`.

### Versions and disk use

Uploading a video under the name of an existing one keeps the old one
as a version ([File Versions](file-versions.md)). What that means for
space:

- **Disk:** while an upload travels, its bytes are on disk as pieces.
  At completion the pieces are assembled into the blob store and then
  removed, so for a moment the new content is there twice: **any
  resumable upload needs free disk of twice its size at the moment it
  completes.** A replace then leaves both contents stored: replacing a
  12 GiB video once needs 24 GiB of free disk at completion and leaves
  24 GiB in use until the version is pruned or deleted. Content
  is deduplicated by chunk, so only what really differs is stored
  twice; two cuts of one video usually differ almost everywhere.
- **Quota:** versions count against the quota, but **a save is never
  refused because of versions.** The upload is admitted when the new
  current content fits beside the account's other current content (for
  a replace: the growth over the file it replaces). If the total with
  history is then over the quota, the oldest versions are removed until
  it fits. With a 20 GiB quota a 12 GiB video can be replaced again and
  again: each time the previous version gives way. Pinned by
  `tests/api/tus_replace_quota.hurl`.
- An unfinished upload does not count against the quota; it is checked
  when the upload is created and again when it completes.

### Reverse proxy

OxiCloud itself has no timeout on these requests. A proxy in front of
it usually does, and usually buffers:

| Setting | Why | nginx | 
|---|---|---|
| Request body size | tus needs only one piece per request (10 MB from the web app). WebDAV sends the whole file in one request | `client_max_body_size 16m;` for tus only, `0` (unlimited) if large WebDAV PUTs must pass |
| Do not buffer uploads | otherwise the proxy stores each request (or a whole WebDAV file) on its own disk first, and the server's offset lags behind what the client sent | `proxy_request_buffering off;` |
| Read timeout | the last tus request waits for completion (see above); a timeout is recoverable on tus, fatal for a single WebDAV PUT | `proxy_read_timeout 600s;` `proxy_send_timeout 600s;` |
| Do not buffer downloads to disk | nginx spools a slow client's download to a temp file, 1 GB by default | `proxy_max_temp_file_size 0;` or `proxy_buffering off;` |
| Pass `Range` and tus headers | they are ordinary headers; a proxy passes them unless told to strip them. `X-HTTP-Method-Override` is not needed | nothing to set |

Caddy and Traefik have no body limit and stream by default; Traefik's
`respondingTimeouts.readTimeout` (60 s by default in v3) must be raised
for single-request uploads of large files. Behind Cloudflare, a request
body is limited to 100 MB on the free and pro plans: tus with 10 MB
pieces passes, a single WebDAV PUT of a video does not.

### Differences from OpenCloud for large files

- OpenCloud keeps expired uploads until an administrator cleans them;
  OxiCloud removes them after 24 hours by itself.
- OxiCloud's REST multipart, deprecated chunked and delta doors keep a
  10 GB limit (reasons in the table above). OpenCloud has no such
  doors; its upload paths are tus and WebDAV, which are unlimited here
  too.
- New accounts get a 10 GiB quota here; set the default quota settings
  for an installation meant for video.

## Known limits

- **`concatenation` and `creation-defer-length` are not offered.**
  Parallel part uploads and streams of unknown length need them.
- **Drops and share links do not accept tus.** An anonymous visitor
  uploads through the drop door only.
- **Unfinished uploads are local files**, not objects in the blob
  backend: see [Storage](#storage-and-tenant-isolation) for what that
  means with several instances.
- **100,000 requests per upload**: 1 TB at 10 MB pieces. See
  [Limits and quotas](#limits-and-quotas).
- **tus is not offered on the native `/webdav` URLs**, only on the
  NextCloud ones ([below the protocol](#tus-on-the-webdav-path)):
  OpenCloud's clients look for it there.
- **A WebDAV lock is checked when a tus upload is created**, not again
  when it completes. A lock taken in between does not stop the
  completion; `If-Match` does, and the replaced content is a version.
- **External mounts.** A tus upload aimed at an external mount is
  refused when created (400; audit `tus.create_rejected`, reason
  `external_mount_target`): only the direct upload door streams to a
  mount's provider. That door takes `on_conflict=fail` only for a mount.
- **Web app: files of 100 MiB and more only.** The browser uploader
  sends those through tus (`frontend/src/lib/api/endpoints/tusUpload.ts`)
  and smaller ones through the delta or multipart path as before.

## Tests

| What | Where |
|---|---|
| Offset durability across a restart; 8 requests racing one offset; two uploads racing one name under each rule; stale update and conflicted copy; quota at creation and completion; budgets; creator-only access; expiry job (removal, pause on unlink failure, orphan sweep, resume); a cut-off completion adopted once | `src/application/services/resumable_upload_service_it.rs` (integration, real PostgreSQL and files) |
| Every status code and header of the protocol; conflict rules on the tus door | `tests/api/tus_resumable_upload.hurl` |
| A `PATCH` cut off mid-body and resumed, byte-identical result; expiry (410, then the job); an administrator's clean of expired uploads; Range requests on a streamed file | `tests/api/tus_resume_check.sh` |
| Replacing a file over tus with the quota nearly full: admitted on growth, oldest version gives way, a new file that does not fit is 507 | `tests/api/tus_replace_quota.hurl` |
| The capture date of a video is read in ranges from the blob store: bounded reads whatever the size, index at the start or the end, no temp copy | `media_metadata_service.rs` unit tests; `blob_handler.rs` `rechunk_integration_tests` |
| A 12 GiB file: client killed, server killed, resumed, BLAKE3-identical download, Range requests, replace as a new version, completion cut by a client timeout, capture date stored with the temp directory within 64 MiB; time and memory measured | `tests/large-file/run.sh` (opt-in: about 50 GiB of free disk; not part of any default suite) |
| Web app uploader: offsets, resume after a failed request and after a reload, 423, 409, expiry, quota refusal, cancel | `frontend/src/lib/api/endpoints/tusUpload.test.ts` |
| `replace` and `conflicted_copy` on the REST and WebDAV doors, each next to the unchanged default | `tests/api/upload_conflict_policies.hurl` |
| Two tenants: 404 across tenants on every verb, per-tenant rows, byte directories and blobs, tenant quota, expiry per tenant, audit reasons | `tests/multitenant/60_resumable_uploads.hurl`, `61_resumable_expiry.hurl`, `run.sh` |
| The table under row-level security with the runtime role | `tests/multi_tenant_db_isolation.rs` |
| Unmodified `tus-js-client` and `tuspy`: chunked upload, abort and resume | `tests/tus-clients/run.sh` (needs network; not part of `just api-test`) |
