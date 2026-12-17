# Multi-tenant fork — M2 plan and results (file platform)

Status: phases A to D merged (fork `main` 05bc7ed0). Phase E built on
branch `claude/project-thread-dg1wv6`, awaiting review.
Inputs: [`multi-tenant-m1-results.md`](multi-tenant-m1-results.md),
[`../architecture/multi-tenancy.md`](../architecture/multi-tenancy.md).

## Scope

M2 brings the file platform up to the parity benchmark (OpenCloud) on top
of M1's tenant isolation: immutable versions across every write door,
history and restore, conflict handling, drive ownership and quotas,
upload-only drops, link controls, retention, resumable uploads and the
DAV/sync workflows that depend on them. Every feature must hold the tenant
boundary and ship its own isolation tests. Native client features are out
of scope.

## Phases

Ordered so each phase builds on a choke point the previous one fixed.

| Phase | What | Why this order |
|---|---|---|
| **A** | File versions: kept on every content change, list, download, restore, delete, retention, quota interaction | Every later phase (quotas, drops, tus, DAV) writes content; versions must already catch every write |
| B | Tenant quotas and drive ownership continuity when an owner leaves | Needs A's accounting of version bytes |
| C | Public links and upload-only drops in multi-tenant mode (both refused there in M1) | Needs B's quotas to bound anonymous uploads |
| D | Resumable uploads (tus) and conflict handling | Lands on the same write choke point as A |
| E | WebDAV / Nextcloud surfaces in multi-tenant mode, including the NC versions endpoint | Last: depends on A–D and has the widest client matrix |

## Decisions

- **Old versions count against quotas; the oldest are pruned when a save
  would go over** (Coleman, 2026-12-06). A save is never refused because
  of version history alone — the same rule as Nextcloud's versions app.
  Rejected: versions free of quota (an unbounded, invisible cost to the
  operator) and refusing saves when history fills the quota (data the
  user is writing now outranks data they replaced).
- **One choke point.** The old content becomes a version inside
  `FileBlobWriteRepository::swap_blob_hash`, in the same statement as the
  swap. REST PUT, by-hash, delta, chunked, WebDAV, Nextcloud, WOPI and
  collaborative saves all land there, so no door can skip it. Rejected:
  per-handler snapshots (each new door would be a silent hole).
- **The blob reference moves, it is not copied.** The replaced blob's
  reference passes from the file row to the version row, so keeping a
  version costs no byte copy and no extra ref-count round trip.
- **Allowed in multi-tenant mode** from the start: the table is tenant
  scoped like `storage.files`, so there is nothing to force off.

Design detail: [`../architecture/file-versions.md`](../architecture/file-versions.md).

### Phase B decisions

- **Tenant quota counts files plus versions; history gives way** (same
  rule as phase A, one level up). The upload gate counts current content
  only; once a write lands over the quota, the tenant's oldest versions
  across all its drives are pruned. Set by the platform operator, read by
  the tenant's admins. Rejected: summing the tenant's drives on every
  write (O(drives) on the upload path); row-level triggers on drives (a
  statement touching many drives would take the tenant row between
  drive rows, breaking the drive-then-tenant lock order every usage
  write follows). Chosen: statement triggers over a counter row that
  exists only while a quota is set, so tenants without one pay nothing.
  Detail:
  [`../architecture/storage-quotas.md`](../architecture/storage-quotas.md#tenant-quota).
- **Owner departure, approved by Coleman as a package** (2026-12-06):
  deleting a user deletes no files; deactivation moves nothing but gives
  a successor custody at once, undone exactly by reactivation; delete or
  "transfer now" hands the personal drives over whole, as extra drives of
  the successor; a successor without room is refused and nothing
  changes; single-tenant installs included. Calendars, contacts,
  playlists, mounts and face data still go on delete.
- **Custody is a folder grant on the personal root, not a drive grant.**
  A personal drive has one owner, whose envelope it charges; a second
  drive owner would split the accounting.
- **The root is renamed in place** to "<user>'s files": nothing is lost
  and no id changes (the path triggers re-derive the subtree's paths).
  The previous name is in the audit line and the response. Rejected:
  keeping "Personal" (indistinguishable drives, and drives have no name
  column) and a new root with the contents moved under it (changes the
  root's id, breaking grants and links on it).
- **Every personal drive a user owns moves**, not only the default one:
  a drive handed over once must move on when its new owner departs, or
  that departure leaves it with no owner.
- **The drive and user gates count current content, like the tenant
  gate** (review follow-up, 2026-12-06). Phase A's "never refused
  because of history alone" held only after a save; the pre-write
  gates still counted history, so every write door returned 507 while
  old versions filled the quota. Now a gate whose counter would refuse
  asks `storage.file_versions_room` whether the write fits beside
  current content, and the oldest versions are pruned
  (`file_versions_settle`, unchanged) once the write has landed and
  taken the drive or envelope over. Rejected: pruning inside the gate
  (a first version of this fix). Several doors run the user and the
  drive gate as two calls, and the REST upload runs one before the body
  is spooled; history pruned there is lost even when a later gate
  refuses or the upload fails, and a write into a shared drive would
  prune the uploader's personal history for bytes that never land in
  their envelope.
- **Empty personal drives are removed at delete, not handed over**
  (**confirmed by Coleman 2026-12-06**; one branch in `hand_over`, one
  port method). Handing every drive over left the successor an empty
  "<user>'s files" for each user who never stored anything (the API
  suite's admin collected 111 in one run). Empty means no files and no
  folders besides the root, trashed or not (so no trash and no
  versions), and no grant or link on the drive or its root for anyone
  but the departing user. A drive with anything at all, a colleague's
  grant or a public link included, is handed over whole. The test and
  the removal are one statement on the drive row the departure locked
  in an earlier statement, so nothing can land in between. Rejected:
  testing in the statement that takes the lock (its snapshot predates
  a write the lock waited for, and the drive's cascade would delete
  that write); reusing the drive-delete rule's `is_empty` (it ignores
  the trash, so trashed files would go with the drive); leaving the
  default drive to the user row's cascade (no cascade reaches a
  drive handed over earlier, so two paths instead of one). "Transfer
  now" is unchanged: the user stays.

Detail: [`../architecture/owner-departure.md`](../architecture/owner-departure.md).

### Phase C decisions

Each of these changes what an operator or a tenant gets. Where the brief
left a choice open, the safest default was taken and there is one
setting. **Confirmed by Coleman 2026-12-06** as one package.

- **Links and drops are off per tenant until its administrator enables
  them** (multi-tenant mode only; a single-tenant install keeps every
  default "allowed", as before). One policy row per tenant
  (`links_enabled`, `drops_enabled`, `require_password`,
  `max_expiry_days`), set at `PUT /api/admin/tenant/link-policy`.
  Rejected: a server-wide switch (one tenant's choice would be every
  tenant's) and on-by-default (a tenant that never thought about public
  links would have them).
- **A token on the wrong tenant's hostname is an unknown token.** Same
  status, same body; the real reason goes to the audit log only
  (`token_of_other_tenant`), looked up after the answer is decided and
  detached from the request. Rejected: a redirect to the right hostname
  (it confirms the token exists and names another tenant).
- **Switching links off closes existing links and open visitor sessions
  at once, and keeps the rows.** Switching back on reopens them.
  Rejected: deleting links on switch-off (not reversible).
- **Password and expiry rules bind new and changed links only.** Existing
  links are not revoked retroactively. Rejected: closing every
  non-compliant link when the rule is set (silently breaks links people
  have already sent; the administrator can switch links off instead).
- **Two permission levels: `read` and `upload_only`.** No "upload and
  read". A drop has no token grant and issues no visitor session, so
  "cannot list, read, download, overwrite or delete" is the absence of a
  credential, not a rule someone must remember to check.
- **A drop's receipt says only "received" and the size.** Collisions are
  renamed on the server and the stored name is not returned, so a visitor
  cannot learn what the folder holds.
- **Every drop has a per-file cap.** The link's own, else
  `OXICLOUD_DROP_DEFAULT_MAX_FILE_BYTES` (100 MiB). Total bytes and file
  count are optional per link. The counters are the reservation (one
  conditional `UPDATE`), and count what was accepted, not what the folder
  still holds.
- **Dropped bytes count against the folder's drive, its owner and the
  tenant**, through the same quota check and write path as a signed-in
  upload. Over quota is 507 for the visitor and an audit line for the
  operator.
- **A drop acts with its creator's authority.** Each upload re-checks
  that the creator still has write access and is active. While the
  creator is deactivated the drop is closed (read links stay open, as in
  phase B); after handover the drive's new owner holds it and it works
  again.
- **Drop uploads are rate limited per client address and link**
  (`OXICLOUD_RATE_LIMIT_DROP_MAX` 30 per
  `OXICLOUD_RATE_LIMIT_DROP_WINDOW_SECS` 60).
- **No new web UI.** The share dialog was not broken by the API change,
  so the tenant policy and drop creation are API only for now.

Detail: [`../architecture/public-links-and-drops.md`](../architecture/public-links-and-drops.md).

### Phase D decisions

Each of these changes what an operator, a tenant or a client gets. Where
the brief left a choice open, the safest default was taken and there is
one setting. **Amended on 2026-12-07 by Coleman's decision to match
OpenCloud: see the amendment after the table of defaults.**

- **tus 1.0.0, on its own endpoint (`/api/uploads/tus`).** Extensions:
  creation, creation-with-upload, expiration, termination, checksum. The
  existing chunked protocol (`/api/uploads`) and Nextcloud chunking are
  untouched. Rejected: extending the chunked protocol (no standard
  client speaks it, and a cut-off chunk is lost whole); the IETF
  "Resumable Uploads for HTTP" draft (still a draft, few clients);
  serving tus on the existing `/api/uploads/{id}` paths (two protocols
  on one URL, told apart by a header).
- **State in PostgreSQL, bytes as local scratch files.** One row per
  upload in a tenant-scoped table; the offset moves only by a
  conditional `UPDATE`, after the part was fsynced. Rejected: state in
  memory or in sidecar files (lost on restart, outside row-level
  security, no atomic claim); parts as objects in the blob backend
  (a different multipart API per backend, and unfinished bytes are
  scratch by the repository's own storage rule).
- **Only the creator, in the creating tenant; no exception for
  administrators.** Everyone else gets the 404 of an unknown id on every
  verb, and the audit log gets the real reason (`not_creator`,
  `upload_of_other_tenant`, `unknown_upload`). Rejected: letting anyone
  with write access to the target continue an upload (an upload URL
  would become a shared capability, and the completing request's
  permissions would not be the creator's).
- **Permission and quota are checked at creation and again at
  completion.** A refused completion (409, 412, 507, 404) keeps the
  bytes; the client retries with an empty `PATCH`. Rejected: checking
  only at creation (a revoked grant or a filled quota would be ignored
  for up to 24 h); discarding the bytes on refusal (a multi-gigabyte
  re-upload to answer a rename question).
- **Unfinished uploads are bounded by what they DECLARE, per user and
  per tenant.** 20 GiB and 100 GiB by default
  (`OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_USER`, `..._PER_TENANT`); a new
  upload over a budget is 507. Rejected: counting bytes received (many
  parallel creations each see room, then all fill up); counting
  unfinished bytes against the storage quota (a stalled upload would
  eat a user's quota and prune their versions for bytes that are not a
  file).
- **Expiry is 24 h after the last received byte**
  (`OXICLOUD_TUS_UPLOAD_TTL_SECS`), enforced by the row at once (410)
  and cleaned up by a job that pauses at a cursor with the reason
  `partial_bytes_unlink_failed` when bytes cannot be removed. Rejected:
  a fixed lifetime from creation (a slow, large, healthy upload would
  expire mid-flight).
- **Conflict defaults are the strict ones, and no existing door changes
  its default.** A taken name is 409 (`on_conflict=fail`); `rename` and
  `replace` are per-request options. `replace` is new on every create
  door and needs `Update` on the file it lands on. A changed file is
  412; `on_stale=conflicted_copy` is the per-request option and stores
  `<name> (conflicted copy <date> <user>).<ext>` beside it. Rejected:
  conflicted copies by default (clients that expect 412, such as
  Nextcloud's, make their own conflict files and would get two);
  merging; letting `Create` on the folder be enough for `replace` (a
  contributor could overwrite files they may not edit).
- **The tus door checks the name twice:** at creation (so a client hears
  "taken" before sending the bytes) and at completion (where the rule is
  applied, since the name can be taken meanwhile).
- **One upload becomes at most one file.** Completion holds a claim in
  the row, runs detached from the request, renews and re-checks the
  claim right before the write, and a retaken completion adopts the file
  a dead one left. Rejected: completing inside the request (a client
  hang-up strands the claim); a lock in memory (not shared between
  instances, gone on restart).
- **Checksums: sha1, sha256, md5, blake3; a mismatch is 460 and the
  body is discarded.** The stored file is re-hashed on write regardless.
- **Not offered:** `concatenation`, `creation-defer-length`; tus for
  drops and share-link visitors; tus into an external mount (400).
- **No new web UI.** The browser keeps the chunked uploader.

Detail: [`../architecture/resumable-uploads.md`](../architecture/resumable-uploads.md).

Defaults as decided by Coleman on 2026-12-07 (the first table of this
phase, before that decision, had: 24 h after the last byte, 10 GB,
20 GiB, 100 GiB, refuse on a taken name):

| Choice | Default | How to change |
|---|---|---|
| Lifetime of an unfinished upload | 24 h from its creation | `OXICLOUD_TUS_UPLOAD_TTL_SECS` |
| Largest resumable upload | no cap; quotas decide | `OXICLOUD_TUS_MAX_UPLOAD_SIZE` |
| Unfinished uploads per user (declared bytes) | no cap | `OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_USER` |
| Unfinished uploads per tenant (declared bytes) | no cap | `OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_TENANT` |
| tus: name already taken | new version of that file (`replace`) | per upload: `on_conflict` = `rename` or `fail` |
| tus: file changed since the client's base | refuse (412) | per upload: `on_stale` = `conflicted_copy` |
| REST and WebDAV doors | every default as before | per request: `on_conflict=replace`, `on_stale=conflicted_copy` / `X-OxiCloud-On-Stale` |
| WebDAV single PUT size | no cap (was 1 GiB) | `OXICLOUD_DIRECT_PUT_MAX_BYTES` |
| Who may continue an upload | its creator only | not configurable |
| Who may list and remove unfinished uploads | the creator; the tenant's administrators | not configurable |
| Expired uploads | deleted automatically, every 15 min (confirmed); row-less upload directories removed after 1 h | not configurable |

### Phase D decisions, amended 2026-12-07: match OpenCloud, large video files

Coleman, 2026-12-07: **"I want the same as when OpenCloud uses"**
(match OpenCloud defaults), **"Delete expired uploads automatically"**
and **"I may upload video files so let's make it more like
OpenCloud"**. These replace the choices in the list above wherever the
two disagree; the list is kept for its reasoning and its rejected
alternatives. The OpenCloud side is OpenCloud 9.1.1 as read from
docs.opencloud.eu, not measured. Table of every setting:
[`../architecture/resumable-uploads.md` § OpenCloud parity](../architecture/resumable-uploads.md#opencloud-parity).

- **Lifetime: 24 h from creation, not extended by activity.** Was 24 h
  after the last byte. The cost named above (a slow, healthy upload can
  expire mid-flight) is accepted; `OXICLOUD_TUS_UPLOAD_TTL_SECS` is the
  remedy.
- **No cap on the size of a resumable upload.**
  `OXICLOUD_TUS_MAX_UPLOAD_SIZE` (new, `0` = none) replaces the shared
  `OXICLOUD_MAX_UPLOAD_SIZE` on this door; `Tus-Max-Size` is sent only
  with a cap. Quotas decide. The request limit per upload went from
  10,000 to 100,000 (1 TB at 10 MB pieces): the one size bound left
  that is not a quota, because the row holds one entry per request.
- **No caps on unfinished uploads.** Both budgets default to `0` = none
  (were 20 GiB per user, 100 GiB per tenant). What that gives up: an
  account can now reserve disk up to its quota in declared size for 24
  hours with uploads it never finishes, and those bytes are outside the
  quota while they wait. The settings remain.
- **A taken name becomes a new version** (`on_conflict=replace` is the
  tus default; `rename` and `fail` per upload). Needs `Update` on the
  existing file. The REST and WebDAV doors keep their defaults.
  A folder of that name is NOT refused as in OpenCloud: OxiCloud lets a
  file and a folder share a name on every door, and that rule was not
  changed here.
- **Stale copy: 412, unchanged.** `on_stale=conflicted_copy` stays
  opt-in.
- **Tenant administrators list and remove unfinished uploads**
  (`/api/admin/tenant/uploads`), tenant-scoped; they still cannot
  continue one. Replaces "no exception for administrators" for viewing
  and removing only.
- **Checksums:** `adler32` added (crate `adler2`, already in the
  lockfile through `flate2`; 0BSD OR MIT OR Apache-2.0). Metadata keys
  as OpenCloud's clients send them: `mtime` in Unix seconds, `checksum`
  as `<algorithm> <hex>` of the whole file, verified at completion
  (mismatch: 460, the upload is discarded). `ETag` and `OC-FileId` on
  the completing response.
- **Expired uploads are deleted automatically** (the job, every 15
  minutes). Confirmed by Coleman; the deliberate difference from
  OpenCloud, which waits for an administrator.
- **WebDAV single PUT: no cap by default**
  (`OXICLOUD_DIRECT_PUT_MAX_BYTES=0`, was 1 GiB). It streams to disk, so
  a cap only decided who was refused. Kept as a setting.
- **Kept at 10 GB, on purpose:** the REST multipart doors (the router's
  body limit, shared with endpoints that buffer; one request cannot be
  resumed), the delta upload (its commit holds the whole chunk list in
  memory) and the deprecated REST chunked door (superseded by tus;
  configurable).
- **Quotas were not changed.** The 10 GiB default for new accounts is
  now the first limit a large video meets.
- **The web app sends files of 100 MiB and more through tus**
  (`tusUpload.ts`: fetch, 10 MB pieces, resume after a dropped
  connection and, by a remembered URL, after a reload). No new npm
  dependency. Before, such a file went through the delta path under a
  4-minute deadline with one retry and could not resume.
- **A running completion renews its claim every minute.** Found while
  removing the cap: the claim was renewed only before the write, so a
  completion longer than 15 minutes could be taken over by the client's
  own retry and never finish. Pinned by
  `a_long_completion_keeps_its_claim_and_is_not_taken_over`.

Follow-ups from this amendment:

- **Capabilities advertising** (`files.tus_support`, `max_chunk_size`
  10000000) and a WebDAV-path tus endpoint, so OpenCloud's own clients
  find the door: phase E.
- ~~Media metadata copies a whole video to `OXICLOUD_TEMP_DIR` to read
  its header.~~ **Done 2026-12-07.** Capture dates (video, large
  images), document creation dates and audio tags are parsed through
  `BlobSeekReader`: ranged reads from the blob store, at most 4 MiB in
  memory, nothing in the temp directory. Two whole-file copies remain,
  both capped and both on purpose: the video thumbnail (ffmpeg needs a
  local file; storage disk, 2048 MB cap kept) and the rescan job's
  ffprobe check (temp directory, 512 MiB cap). Image thumbnails and
  face indexing read a photo into memory with no byte cap of their own
  (a pixel cap applies after decoding the header): not a video path,
  not changed here.
- **File and folder sharing a name.** OpenCloud refuses it; OxiCloud
  allows it on every door. Changing it is a naming-rule change for all
  doors, not a tus setting.
- **Disk needed at completion is twice the upload** (pieces, then the
  blob). Assembling straight from the pieces into chunks without a
  second copy would remove that.
- **The delta and multipart doors** could hand large files to tus on
  the server side instead of refusing above 10 GB.

### Phase E decisions

Brief: serve WebDAV and the Nextcloud surface per tenant; match
OpenCloud 9.1.1 where a default is a choice, unless unsafe. The OpenCloud
values are the ones named in the brief or read from its documentation in
phase D; no OpenCloud server was run. Design:
[`../architecture/multi-tenancy.md` § WebDAV and Nextcloud clients](../architecture/multi-tenancy.md#webdav-and-nextcloud-clients-m2-phase-e).

| Choice | Value here | OpenCloud | |
|---|---|---|---|
| tus advertised in the capabilities | `version` and `resumable` `1.0.0`, `max_chunk_size` 10000000, `http_method_override` empty | same | Same |
| tus `extension` list | the five OxiCloud offers | its own list | **Different on purpose:** the list has to be true |
| Where clients `POST` tus uploads | the WebDAV folder URL (`/remote.php/dav/files/...`) | the WebDAV folder URL | Same idea; `/dav/spaces/...` is not served |
| File versions over the sync API | on (`files.versioning: true`) | on | Same |
| Version URLs | Nextcloud's `/remote.php/dav/versions/...` | `/remote.php/dav/meta/{id}/v` | **Different:** the brief asked for Nextcloud's |
| Stale `If-Match` | 412; a conflicted copy only when asked for | 412 | Same |
| Largest single PUT | no cap (phase D) | no cap | Same |
| WebDAV in multi-tenant mode | on | on | Same |
| Nextcloud API | off until `OXICLOUD_ENABLE_NEXTCLOUD=true`, as in single-tenant mode | not a separate switch | **Different:** the existing default was not changed |
| CalDAV and CardDAV in multi-tenant mode | off | served by a separate component (Radicale) | Off, see below |

- **The allowlist names leaves, not prefixes.** `/remote.php`, `/ocs` and
  `/index.php` stay closed; the paths the file clients use are opened one
  by one. A route added later is refused until somebody lists it.
- **CalDAV, CardDAV and calendars stay off.** The rows are tenant-scoped,
  the doors were not reviewed: well-known discovery, principal URLs,
  shared calendars and sync collections each need it. Not trivially
  contained.
- **An upload's preconditions are one compare-and-write** on native PUT,
  Nextcloud PUT, Nextcloud chunked MOVE and tus, through one function
  (`store_put`), with the full content hash. Rejected: a lock around
  check and write (a second process would not see it).
- **Quota gates moved into the service.** The DAV handlers asked for the
  user's quota only, and the chunked MOVE for none. Rejected: adding the
  missing checks to each handler.
- **Locks are keyed by drive and path.** Rejected: by tenant and path,
  which would have left two users of one tenant blocking each other.
- **One upstream fix was taken, and nothing else:** AtalayaLabs/OxiCloud
  `1530f50d8e60a631b4a14a7b16d68928732c7d05`, "fix(nextcloud): assemble
  chunked uploads in numeric chunk order" (upstream PR 1010, issue 907),
  author Manoj Kumar, 2026-12-11. Applied unchanged. The other assembly
  paths do not sort names: `/api/uploads` sorts integer indices, tus
  reads its parts in database order.

## Phase E results

Built on `05bc7ed0` (fork `main`, phases A to D).

| Requirement | Result | Evidence |
|---|---|---|
| WebDAV (`/webdav`, drive-root) and the Nextcloud surface served per tenant; the rest still refused | Pass | `tests/multitenant/70_webdav_and_nextcloud.hurl` (124 requests), `71_webdav_drive_root.hurl` (12, after a restart); `10_two_tenants.hurl` section 5 (CalDAV, CardDAV, Nextcloud calendars, well-known still 404); unit tests of the allowlist in `middleware/tenant.rs` |
| App passwords and Basic auth per tenant | Pass | `70_*` section 2: A's password refused on B on every door right after it was cached on A, same 401 as an unknown one; audit `credential_of_other_tenant`; `multi_tenant_db_isolation.rs` step 11 |
| Login Flow v2 per tenant | Pass | `70_*` section 5: describe, options, grant, deny and poll on B are 404 or have no effect, the flow still completes on A, the minted password works on A only; URLs carry the request's hostname |
| Foreign file ids, version names, trash ids, drive markers, upload ids and sessions answer like unknown ones | Pass | `70_*` section 4 compares the bodies; `run.sh` finds each audit reason |
| Refusals audited | Pass | `run.sh` looks for 19 audit patterns after step 70; no part of an unmatched password and no poll token in the log |
| Nextcloud versions endpoint | Pass | `tests/api/nc_file_versions.hurl` (list, GET, HEAD, restore by MOVE and COPY, two versions in one second, read-only credential, lock, other user); `70_*` section 4 across tenants |
| Capabilities: tus keys, existing keys kept | Pass | `tests/api/nc_status_capabilities.hurl`; `70_*` section 1 per tenant |
| tus on the WebDAV path | Pass | `tests/api/nc_webdav_write_rules.hurl` section 6; `70_*` section 4; unmodified `tus-js-client` 4.3.1 on both tenants' hostnames (two uploads each, one interrupted and resumed: byte-identical; each tenant's app password 401 on the other) |
| `If-Match` compare-and-write in one statement | Pass | `tests/api/webdav_if_match_race_check.sh`: a save lands while a conditional PUT is half sent, the slow one gets 412, on both WebDAV doors; integration test `of_simultaneous_conditional_saves_exactly_one_lands` (10 rounds of 6 savers) |
| Quotas on these doors, tenant quota included | Pass | `70_*` section 7 (tenant L: `quota-available-bytes` and OCS `free` 40, a 41-byte PUT 507 on three doors); `nc_webdav_write_rules.hurl` section 4 (shared drive's own cap) |
| Chunked uploads: numeric order, staged per tenant | Pass | `70_*` section 3 and `nc_webdav_write_rules.hurl` section 1 (chunks 1 to 11 without leading zeros, compared byte for byte); directory checks in `run.sh` |
| CalDAV, CardDAV, calendars | Off, by decision | Phase E decisions above |

### Regression run (2026-12-16, NexusNode01, Docker Desktop + WSL)

All on the final code, after the review fixes.

| Suite | Result | Baseline (phase D, same machine) |
|---|---|---|
| `just check` (fmt, clippy `-D warnings`) | clean | clean |
| `just test` (unit) | 1,791 passed, 3 ignored | 1,771 passed |
| `just test-integration` | lib 1,945 passed, 3 ignored; `multi_tenant_db_isolation` passed (three runs; one before them failed, see below) | lib 1,924 passed |
| `just api-test` (`WOPI_MOCK_PORT=19100`) | main batch 171 of 171 files, 4,248 requests; every later phase passed; storage cleanup: every consistency job clean; litmus not installed, skipped | 169 files, 4,134 requests |
| `tests/multitenant/run.sh` | PASS: 15 Hurl runs, 480 requests, every DB, disk and log check | PASS, 338 requests |
| Frontend (`npm run check`, `npm run test:unit`) | clean; 1,180 passed, 2 skipped | same |
| OpenAPI | regenerated (`OXICLOUD_VERSION=0.10.1`): spec and TS SDK unchanged; "macro and policy agree on every operation" | regenerated |
| `tests/tus-clients/run.sh` | PARTIAL: `tus-js-client` 4.3.1 passed, also on the WebDAV folder URL; tuspy not run (it would have to be downloaded again) | both clients passed |

An earlier full API run failed 2 of 171 files: the first version of the
"no chunks" rule refused an empty upload that creates a new file, which
`nc_multidrive_move_regression.hurl` and `nc_webdav_client_mtime.hurl`
pin as allowed. The rule was narrowed; those files are unchanged.

One integration run failed 4 tests of `subject_group_pg_repository`, code
this phase does not touch: they borrow whichever user `auth.users` returns
first, and another test deleted that user in between
(`subject_group_members_added_by_fkey`). See the follow-ups.

Found and fixed while building, each pinned by the test named:

- **A chunked upload with a missing chunk was stored as complete.** When
  a chunk was refused (507 on a full quota, for one) the final MOVE
  assembled what had arrived and answered 201: a truncated file, or an
  empty one in place of the old content. The client's `OC-Total-Length`
  is now compared (400; audit `upload.assembly_rejected`), as Nextcloud
  does. Without the header the client is still taken at its word, except
  that a session without chunks does not empty a file that has content.
  Affected single-tenant installs too. (`nc_webdav_write_rules.hurl`,
  `70_*` section 7, unit test `only_a_whole_file_is_assembled`)
- **A chunked MOVE ignored `If:` and WebDAV locks**, so a large file
  somebody had just changed was overwritten without a word, while the
  same save as a small PUT got its 412. (`nc_webdav_write_rules.hurl`
  section 3)
- **WebDAV locks were keyed by path alone**: two users with a file at the
  same path locked each other out. (`the_same_path_in_two_drives_is_two_locks`)
- **A lock could be refreshed by anyone who knew its token**, from any
  URL. (`a_lock_is_refreshed_by_its_owner_where_it_applies`)
- **A shared drive's own quota did not hold** over WebDAV, and the
  chunked MOVE checked no quota. (`nc_webdav_write_rules.hurl` section 4)
- **Restoring a trash item that is not there answered 201**, deleting one
  204. Now 404. (`nc_webdav_write_rules.hurl` section 5)
- **`files.versioning` was a hardcoded `false`**, so no client offered
  file history. (`nc_status_capabilities.hurl`)
- **A COPY or MOVE to another hostname was carried out on this one.** In
  multi-tenant mode that is now 502. (`70_*` section 5)
- **Chunks and MOVE for an unknown upload session were a 500.** Now 404.
  (`nc_webdav_write_rules.hurl` section 1)

A second, read-only review of the finished change found no way from one
tenant to another, and these, all fixed here:

- **A tus upload to a WebDAV folder ignored `If-None-Match: *`** and
  replaced the file. (`nc_webdav_write_rules.hurl` section 6)
- **A lock taken while such an upload was open did not hold** against its
  last `PATCH`. (same section)
- **Abandoned Nextcloud chunk sessions were never removed**: any tenant's
  user could fill the disk all tenants share. Removed after 24 idle hours
  by the existing expiry job. (`72_chunk_session_expiry.hurl`, unit test
  `only_this_tenant_s_abandoned_sessions_are_removed`)
- **The back-off of failing clients was shared between tenants** behind
  one address. (`one_tenant_s_failures_and_successes_stay_its_own`)
- **Log lines:** the poll token of a pairing was logged with the request
  body, its login URL at INFO; a refusal for another user's URL, an
  unreadable credential and a full user or drive quota left no audit
  line. (log checks in `run.sh`)

### Phase E follow-ups

- **Desktop client and rclone were not run.** Neither is installed on the
  test machine, and the image of `tests/nextcloudcmd` has to be
  downloaded and built first. The repository's own suite for it exists;
  it does not know tenants yet.
- **CalDAV, CardDAV and calendars** in multi-tenant mode.
- **DELETE and MOVE on the Nextcloud door do not enforce WebDAV locks**;
  the native `/webdav` door does. Pre-existing.
- **`If-None-Match: *` on a PUT is check-then-write**: two clients
  creating the same file at once can both pass it. The second write is an
  overwrite and the first content is kept as a version.
- **Unfinished Nextcloud chunk sessions have no size budget.** Each is
  held to the quotas by itself, several at once are not added up. The tus
  door has such budgets (off by default, as in OpenCloud).
- **tus on the native `/webdav` URLs**, and OpenCloud's `/dav/spaces/...`
  and `meta/{id}/v` URLs.
- **Version labels and deletion over the Nextcloud API** (405 today, REST
  has deletion).
- **Mails with a link** (login help, magic links) use the instance's base
  URL, not the tenant's hostname.
- **The subject-group integration tests can fail by chance**: their
  `ensure_admin` takes any row of `auth.users`, which may be another
  running test's. They should create their own user.
- **WOPI `PutFile` reports a full quota as 500**, and the REST trash
  answers success for an id that is not there.

## Phase E follow-up: a failed MOVE lost the file it was to replace

On `333933d1` (fork `main`, phases A to E). Not a regression of this fork:
the code came with upstream. Design:
[Replace Flow](../architecture/file-system-safety.md#replace-flow-move-and-copy-onto-an-existing-item).

**The bug.** `MOVE x.txt` over `b/y.txt`, while `b` has an `x.txt` of its
own, answered 409 and `y.txt` was gone: for good at `/webdav`, in the trash
at `/remote.php/dav`.

**The cause.** Replacing the destination, moving and renaming were three
commits in the handlers, the destination first. The item went to the new
folder under its old name, collided there with a file that had nothing to do
with the request, and the destination had already been deleted.

### Where it was, and what it does now

| Door | Before | Now |
|---|---|---|
| `/webdav` and `/webdav/@drive`, MOVE | the case above: destination gone for good, file or folder; a successful overwrite deleted it for good too | nothing lost; what is replaced is in the trash |
| the same, COPY | destination deleted before permissions, quota and parent were checked | one transaction, as MOVE |
| `/remote.php/dav`, MOVE | a file went to the trash, a folder was gone for good; missing parent 404 | in the trash; 409 |
| `/webdav`, MOVE or COPY of a file onto its own path written with `//` | the file was deleted for good | 403, nothing changes |
| Nextcloud, MOVE onto the own path written with `//` | a folder was deleted for good, a file went to the trash | 403, nothing changes |
| WebDAV, onto the top folder of another drive | 204, and that whole drive was destroyed | 403 |
| WebDAV, between an external mount and the regular storage | refused, after the destination had been removed | 405, both kept |
| External mounts: REST rename, move, batch move onto a taken name | 200, the other file silently overwritten (mounts have no trash) | 409 |
| External mounts: DAV MOVE to a new name | overwrote a file with the old name in the target folder | 201, nothing else touched |
| REST move of a folder into its own grandchild | 200, the subtree gone from every listing and path, and reachable by its id only | 400 |
| Every door: a file moved or copied into a folder that is going to the trash at that moment | could end up live in a trashed folder, visible nowhere, and be deleted with it | goes to the trash with it, or 404 / 409 and nothing changes |
| Every door: the server loses its database connection right after the commit | move reported as failed although it had happened | nothing that can fail runs after the commit |
| REST and batch move, rename and copy in the regular storage | 409, nothing lost | same |

`Overwrite: f` in lower case was taken for `T` at `/webdav`. It is a 412 now.

### Decisions

- **One service for every door** (`placement_service.rs`), one set of
  statements (`displacement.rs`), one handler function for WebDAV
  (`dav_transfer.rs`). Rejected: swapping the order in each handler. It
  still leaves steps between which a process can die.
- **Move and rename is one change.** Rejected: a temporary name, which a
  crash would leave behind and a sync client would see.
- **The replaced item goes to the trash** at every door. Nobody sees an
  overwrite coming the way they see a DELETE.
- **`Delete` on the replaced item is still needed**, as before: an Editor
  cannot overwrite by MOVE.
- **In a mount, the file system refuses the taken name** (`renameat2` with
  `RENAME_NOREPLACE`; looks first where the file system lacks it). With a
  folder involved, old and new trade places (`RENAME_EXCHANGE`). It runs as
  one blocking task: between two awaits, a client that hangs up would stop it
  half-way.
- **`a//b` is `a/b`** before anything compares two WebDAV paths. The lookup
  ignores the empty segment, the overlap check and the lock check did not:
  moving a file onto `x//a` deleted `x/a` first and then found nothing to
  move, and a lock on `x/a` did not hold for `x//a`.
- **Two locks against the race with the trash**: a move or copy locks the
  folder it goes into, trashing or deleting a folder locks every folder below
  it first. Rejected: a check after the fact, which has the same gap.

### Evidence

| Requirement | Evidence |
|---|---|
| The reported case, files and folders, on three WebDAV doors, byte for byte; 201, 204, 409, 412; trash and versions; drive top folder | `tests/api/move_replace_regression.hurl` |
| External mounts | `tests/api/external_mounts_replace.hurl`; unit tests in `local_fs_mount_provider.rs` |
| A failure in the middle puts everything back (taken name, vanished source or parent, failing statement, two moves at once, a folder trashed meanwhile) | `replacement_tests` in `displacement.rs`; taking the transaction, the locks or the source check out makes the tests for it fail |
| A mount replace is not cut off by a dropped request | `a_dropped_request_does_not_stop_half_way` in `local_fs_mount_provider.rs` |

### Regression run (2026-12-16, NexusNode01, Docker Desktop + WSL)

| Suite | Result | Phase E |
|---|---|---|
| `just check` (fmt, clippy `-D warnings`) | clean | clean |
| `just test` (unit) | 1,800 passed, 3 ignored | 1,791 passed |
| `just test-integration` | lib 1,965 passed, 3 ignored; `multi_tenant_db_isolation` passed | lib 1,945 passed |
| `just api-test` (`WOPI_MOCK_PORT=19100`) | 173 of 173 files, 4,491 requests; every later phase passed; storage cleanup: every consistency job clean; litmus not installed, skipped | 171 files, 4,248 requests |
| `tests/multitenant/run.sh` | PASS: 15 Hurl runs, 480 requests, every DB, disk and log check | PASS, 480 requests |

No frontend file changed, so its suites were not run. Nor were the real
WebDAV clients (litmus, rclone, nextcloudcmd).

### Left

- **`DELETE` at `/webdav` is permanent**, with the trash switched on too.
  The user guide said otherwise and is corrected; the Nextcloud door and
  REST use the trash. Left for a decision, because clients that clean up
  after themselves would start to fill the trash.
- **A REST delete whose move to the trash fails deletes the file for good**
  (`delete_and_cleanup_with_perms` falls back to it). It should answer an
  error.
- **Deleting the top folder of a shared drive** takes the whole drive with
  it. Over `/webdav/@drive/<drive>/` it is gone for good; over REST the
  folder goes to the trash while the drive stays listed. Only an Owner of
  the drive can do it, but `DELETE /api/drives/{id}` refuses a drive that is
  not empty, and these two doors should as well.
- **An upload into a folder that is going to the trash at that moment** can
  still end up live inside it: the INSERT of an upload does not lock the
  folder or check that it is not in the trash. `lock_parent` in
  `displacement.rs` would close it, at the price of a statement per upload.
- **On the Nextcloud door a MOVE still ignores WebDAV locks**, see the
  phase E follow-ups.

## Phase D results

Built on `29f39c35` (fork `main`, phases A to C).

| Requirement | Result | Evidence |
|---|---|---|
| tus 1.0.0 core and creation, creation-with-upload, expiration, termination, checksum; every status code and header | Pass | `tests/api/tus_resumable_upload.hurl` (85 requests: 201, 204, 200, 400, 404, 409 + offset, 410, 412 + version, 413 + max size, 415, 460, and the headers of each); 423 in `resumable_upload_service_it.rs` |
| Standard clients work unmodified | Pass | `tests/tus-clients/run.sh`: tus-js-client 4.3.1 (Node) and tuspy 1.1.0 (Python), each a chunked upload and an abort-and-resume, results byte-identical |
| Resume after an interrupted `PATCH` | Pass | `tests/api/tus_resume_check.sh` (connection cut mid-body: 786,432 of 3,145,728 bytes kept, `HEAD` reports them, resume gives a byte-identical file); `the_offset_is_durable_and_an_upload_resumes_after_a_restart` |
| Durable state in a tenant-scoped PostgreSQL table | Pass | `multi_tenant_db_isolation.rs` (RLS and composite keys with the runtime role, now including `storage.resumable_uploads`); `run.sh` step 60 row checks |
| Creator only; other user and other tenant get the 404 of an unknown id, audited | Pass | `tus_resumable_upload.hurl` section 4 (other user, admin, unknown and malformed id, on HEAD/PATCH/DELETE); `60_resumable_uploads.hurl` sections 1 to 4; `run.sh` finds `not_creator`, `upload_of_other_tenant`, `unknown_upload` in the audit log |
| Quotas at creation and at completion; `Tus-Max-Size`; in-flight bounds | Pass | integration tests `quota_is_checked_at_creation_and_again_at_completion`, `unfinished_uploads_are_bounded_per_user_and_per_tenant`; Hurl 413 + `Tus-Max-Size`; tenant L's 100-byte quota refuses at creation (507) in `60_resumable_uploads.hurl` |
| Expiry job that pauses at a cursor | Pass | integration test (removal, pause with `partial_bytes_unlink_failed` and the cursor before the failed upload, orphan sweep, resume); `tus_resume_check.sh` part B and `61_resumable_expiry.hurl` (410 at once; the job removes row and bytes; another tenant's unexpired upload untouched) |
| Conflict handling on tus completion: fail, rename, replace; stale 412; conflicted copy | Pass | `tus_resumable_upload.hurl` sections 6 and 7, including a name taken and a file changed while the upload was in flight |
| Conflict options on the REST and WebDAV doors, defaults unchanged | Pass | `tests/api/upload_conflict_policies.hurl` (43 requests: multipart, by-hash, `PUT /content`, `/webdav`, `/remote.php/dav`, each default pinned next to the option); the existing `upload_conflict_resolution.hurl` passes unchanged |
| Racing uploads, real concurrency | Pass | integration tests: 8 concurrent requests for one offset (exactly one accepted), two uploads completing for one name under `fail`, `rename` and `replace`, a completion cut off after its write adopted exactly once |
| Tenant isolation of bytes | Pass | `run.sh` step 60: unfinished parts under `.tenants/<id>/.uploads/tus/` of the right tenant only, nothing in the shared directory, finished blobs in each tenant's namespace only |
| Every refusal audited | Pass | `run.sh` greps `tus.access_rejected` (4 reasons), `tus.create_rejected` (`name_taken`, `above_max_size`, `base_version_changed`), `tus.append_rejected` (`checksum_mismatch`), `tus.upload_expired` |
| OpenAPI and TS SDK | Pass | regenerated with `OXICLOUD_VERSION=0.10.1`; "macro and policy agree on every operation" |

### Regression run (2026-12-06, NexusNode01, Docker Desktop + WSL)

| Suite | Result | Baseline (phase C, same machine) |
|---|---|---|
| `just check` (fmt, clippy `-D warnings`) | clean | clean |
| `just test` (unit) | 1,764 passed, 3 ignored | 1,752 passed |
| `just test-integration` | lib 1,911 passed, 3 ignored; `multi_tenant_db_isolation` passed | lib 1,890 passed |
| `just api-test` (`WOPI_MOCK_PORT=19100`) | main batch 168 of 168 files, 4,095 requests; every later phase passed, including `tus_resume_check.sh`; storage cleanup: nothing left on disk, every consistency job clean; WebDAV, drive-root WebDAV, OIDC and SSO-only chains passed; litmus not installed, skipped | 166 files, 3,965 requests |
| `tests/multitenant/run.sh` | PASS: 11 Hurl files (12 runs), 320 requests, every DB, blob, byte-directory and log check | PASS: 10 files, 270 requests |
| `tests/tus-clients/run.sh` | PASS: tus-js-client 4.3.1 (Node 24), tuspy 1.1.0 (Python 3.14); run natively in WSL rather than in containers | new |
| Frontend (`npm ci`, `npm run check`, `npm run test:unit`) | clean; 1,159 passed, 2 skipped | same |
| OpenAPI | spec and TS SDK regenerated (`OXICLOUD_VERSION=0.10.1`; plain `just gen-openapi` refuses without a release tag, as before); "macro and policy agree on every operation". `just check-openapi-gen` and the breaking-change check (`oasdiff`, not installed) were not run | regenerated |


Found and fixed while building, each pinned by the test named:

- **A tus upload aimed at an external mount's root folder would have
  been stored in OxiCloud's own storage**, under a folder whose listing
  comes from the provider: accepted, counted on quota, never visible.
  Now refused at creation (`external_mounts_rest.hurl`). The chunked,
  by-hash and delta doors have the same gap from before this phase; see
  follow-ups.
- **Three checks in `tests/multitenant/run.sh` could never fail**
  (`! grep ...` under `set -e`, which ignores a negated command): no
  panic in the server log, no blob access without a tenant, no share
  token in the log. Rewritten as `if grep ...; then exit 1; fi`; all
  three hold.

### Phase D follow-ups

- **Web UI.** The browser uploader still uses the chunked protocol; no
  screen lists or cancels unfinished uploads.
- **`concatenation` and `creation-defer-length`** (parallel parts,
  streams of unknown length) are not offered.
- **tus for upload-only drops.** A visitor's large file still has to
  arrive in one request, under the drop's per-file cap.
- **Unfinished uploads are local files.** Several instances need a
  shared upload directory or sticky routing per upload.
- **External mounts on the other doors.** `POST /api/uploads` (chunked),
  by-hash and delta/commit do not check for a mount root either. Not
  changed here (pre-existing, outside this phase); it should get the
  same refusal or a provider stream.
- **WebDAV `If-Match` is check-then-write** (pre-existing). Done in
  phase E: every WebDAV door compares and writes in one statement.
- **The per-user budget caps a single upload.** Raising
  `OXICLOUD_MAX_UPLOAD_SIZE` above 20 GiB needs the budget raised too;
  the server does not warn at start.
- **10,000 requests per upload**, not configurable.
- **WebDAV and the Nextcloud surface are still off in multi-tenant
  mode.** Done in phase E.

## Phase C results

Built on `3f25cd8` (phase B, since merged as `a89f4c0` with the same tree).

| Requirement | Result | Evidence |
|---|---|---|
| A link's token opens only on its tenant's hostnames; elsewhere it is an unknown token | Pass | `tests/multitenant/50_links_and_drops.hurl` (A's token on B's hostname: same 404 body as a random token, for landing, verify and upload); `run.sh` finds `unknown_token` and `token_of_other_tenant` in the audit log and no full token |
| Visitor session and unlock cookie carry the tenant | Pass | `50_links_and_drops.hurl` (A's ring and unlock cookie presented on B: ignored; audit `ring_of_other_tenant`); unit tests in `share_ring.rs`, `share_unlock_cookie.rs` |
| Link tables tenant-scoped (RLS, composite FKs) | Pass | `multi_tenant_db_isolation.rs` step 10 with the runtime role; steps 8-9 (every table scoped, every FK carries `tenant_id`) |
| Off by default per tenant; the admin's switch opens and closes links at once | Pass | `10_two_tenants.hurl` (policy default off, `POST /api/shares` 405); `50_links_and_drops.hurl` (enable, use, disable: link and open session closed, audit `tenant_links_disabled`; re-enable reopens) |
| Expiry, password, permission, download limit, revocation, tenant policy enforced in the service | Pass | `tests/api/link_controls_and_drops.hurl` sections A, B, E, F, G (192 requests in the file) |
| Drop: no list, read, download, overwrite or delete; renamed collisions; no existence oracle | Pass | `link_controls_and_drops.hurl` sections C, D (every other door 401/404 for the visitor; same receipt for a first and a colliding upload; owner sees both files) |
| Drop bounded: per-file cap 413, link caps 507, quotas 507, rate limit 429 | Pass | `link_controls_and_drops.hurl` sections C, G, H; `share_drop_pg_repository.rs` integration tests (each cap, release, expiry, 20 concurrent visitors for 3 slots) |
| Provenance, same write path and blob namespace | Pass | `run.sh` step 50 DB and blob checks (the file, its blob and its `share_drop_uploads` row are tenant A's; nothing in B); `provenance_survives_revoking_the_link` |
| Owner departure: links on a handed-over drive keep working | Pass | `link_controls_and_drops.hurl` section I (same token before and after handover, for a read link and a drop; drop closed while the creator is only deactivated) |
| Refusals audited, password and token never logged | Pass | audit lines checked by `run.sh`; token logged as a short prefix only |

### Regression run (2026-12-06, NexusNode01, Docker Desktop + WSL)

| Suite | Result | Baseline (phase B, same machine) |
|---|---|---|
| `just check` (fmt, clippy `-D warnings`) | clean | clean |
| `just test` (unit) | 1,752 passed, 3 ignored | 1,737 passed |
| `just test-integration` | lib 1,890 passed, 3 ignored; `multi_tenant_db_isolation` passed | lib 1,863 passed |
| `just api-test` (`WOPI_MOCK_PORT=19100`) | main batch 166 of 166 files, 3,965 requests; every later phase passed; storage cleanup: every consistency job clean; WebDAV, drive-root WebDAV, OIDC and SSO-only chains passed; litmus not installed, skipped | 164 files, 3,703 requests |
| `tests/multitenant/run.sh` | PASS: 10 Hurl files, 270 requests, every DB, blob and log check | PASS: 9 files, 194 requests |
| Frontend (`npm run check`, `npm run test:unit`) | clean; 1,159 passed, 2 skipped | same |
| OpenAPI | spec and TS SDK regenerated (`OXICLOUD_VERSION=0.10.1`); "macro and policy agree on every operation"; semantic lint clean. The breaking-change check (`oasdiff`) is not installed on this machine and was not run | regenerated |

Found and fixed while building, each pinned by the test named:

- **A too-large file answered 507 instead of 413** when the link's
  remaining total was smaller than its per-file cap. The stream is now
  always cut at the per-file cap and the total is decided by the
  reservation (`link_controls_and_drops.hurl` section C).
- **Three new settings were missing from the known-settings table**
  (`config_file::known_table_covers_every_env_var` failed); added there,
  to `example.env` and to `docs/config/env.md`.

### Phase C follow-ups

- **Web UI.** No screen for the tenant link policy, for creating a drop,
  or a visitor upload page; all three are API only.
- **A read link's open visitor session outlives a password change** until
  the session expires (8 h). The unlock cookie is revoked at once.
  Closing this needs the ring to carry the password fingerprint too.
- **Retroactive policy.** `require_password` and `max_expiry_days` do not
  close links that already exist.
- **Still off in multi-tenant mode:** ZIP / batch download (including
  through a public link), search, magic-link invitations.
- **Link tokens are unique across the server**, not per tenant. Harmless
  (tokens are random) and what lets the audit name the owning tenant.
- **Drop notifications.** The owner is not told when a file arrives;
  notifications are forced off in multi-tenant mode with the message bus.

## Phase B results

| Requirement | Result | Evidence |
|---|---|---|
| Tenant quota set by the platform, read by the tenant's admins, refused for anyone else | Pass | `tests/api/tenant_quota.hurl`; `tests/multitenant/40_tenant_quota_and_departure.hurl` §1 (A's owner gets 404 on the platform API) |
| A write past the tenant quota is refused (507, audited); a save is not refused for history, the oldest versions are pruned | Pass | `40_tenant_quota_and_departure.hurl` §2–4 (100-byte quota: second upload 507, same-size save keeps current content, history pruned to 0, lifting the quota lifts the refusal); `tenant_quota_pg_repository.rs` integration tests |
| Tenants without a quota pay nothing | Pass | counter row exists only while a quota is set; `run.sh` checks `storage.tenant_usage` is empty after Q's quota is lifted |
| Deleting a user deletes no files; the successor defaults to the deleting admin | Pass | `tests/api/owner_departure.hurl` (delete hands the drive over; default successor in cleanup); every other API file that deletes users now hands their drives to the admin, and the full suite passes |
| Deactivation gives custody, reactivation takes exactly it back | Pass | `owner_departure.hurl` (successor reads the file, then 404 after reactivation); `owner_departure_pg_repository.rs` (an upgraded grant restored with its expiry; a grant changed meanwhile left alone) |
| Delete / transfer now hands the drive over whole: ids, links, grants, trash, versions kept, bytes moved | Pass | `owner_departure_pg_repository.rs`; `owner_departure.hurl` (same file id, "<user>'s files", usage moves) |
| Successor without room: refused, nothing changes | Pass | `owner_departure.hurl` (507 on delete and on transfer; the user still logs in); integration test |
| A handed-over drive moves on when its new owner departs | Pass | `a_handed_over_drive_moves_on_when_its_new_owner_departs`; `owner_departure.hurl` second departure |
| On delete, a completely empty drive is removed instead; anything at all (a trashed file, version history, a grant, a link) keeps it handed over; nothing lands in between (confirmed by Coleman 2026-12-06) | Pass | six `owner_departure_pg_repository.rs` tests (red with the trash ignored, without the earlier lock, or with grants and links ignored); `owner_departure.hurl` (sam's empty drive gone from every list; tom's trash-only drive handed over) |
| The successor's home stays first in `GET /api/folders` | Pass | `owner_departure.hurl` pin; `HOME_ROOT_FIRST` in `folder_db_repository.rs` |
| No write is refused for history alone at the drive or user level either; history gives way oldest first after the write; a refused write costs no history | Pass | `tests/api/file_versions_quota_gates.hurl` (six write doors and a shared drive's cap; red without the fix: 507 at every door); `version_room_integration_tests` |
| Tenant boundary | Pass | `40_tenant_quota_and_departure.hurl` §5 (a successor from another tenant is 400; another tenant's admin gets 404); `run.sh` DB checks (custody and drive rows are Q's); `multi_tenant_db_isolation` (new tables tenant scoped) |
| Refusals audited | Pass | `tenancy.quota_exceeded`, `user.handover_rejected`, `user.files_handed_over` found in the server log by `tests/multitenant/run.sh`; `user.empty_drives_removed` for removed drives |

### Regression run (2026-12-06, NexusNode01, Docker Desktop + WSL)

| Suite | Result | Baseline (same machine, before phase B) |
|---|---|---|
| `just check` (fmt, clippy `-D warnings`) | clean | clean |
| `just test` (unit) | 1,737 passed, 3 ignored | 1,724 passed |
| `just test-integration` | lib 1,863 passed, 3 ignored; `multi_tenant_db_isolation` passed | lib 1,839 passed |
| `just api-test` | main batch 164 of 164 files, 3,703 requests; all phases 178 files, 4,049 requests, 0 failures; storage cleanup: every consistency job clean | 162 files, 3,622 requests; all phases 176 files, 3,968 requests |
| `tests/multitenant/run.sh` | PASS: 9 Hurl files, 194 requests, every DB check | PASS: 8 files, 156 requests |
| Frontend (`npm run check`, `npm run test:unit`) | clean; 1,159 passed, 2 skipped | same |
| OpenAPI | spec and TS SDK regenerated; no new body-less 2xx | — |

The full runs surfaced four things, all fixed on the branch:

- **Home no longer first.** `GET /api/folders` was in name order, so a
  handed-over "<user>'s files" sorted before "Personal" and became
  `$[0]`, which clients and ten API files take as the home. The listing
  now puts the caller's default drive root first.
- **Fixture race in the integration tests.** Five fixtures borrowed
  "a seeded drive" with `LIMIT 1` and no order, which can return a drive
  another test is about to delete; the new departure tests made that
  likely. They now share `integration_test_support::seeded_drive`
  (ci-admin's drive, by name).
- **`storage_cleanup_check.sh`** relied on user deletion cascading the
  users' files. It now drains the handed-over drives with the shared
  ones (no member grant on a personal drive), and deletes folderless
  files first: `PUT /api/files/{id}/move` still accepts
  `folder_id: null`, and no listing returns such a file.
- **Config env-test race** (pre-existing): two test modules in
  `config.rs` each had their own env lock; they now share one.

### Gate fix re-run (2026-12-06, NexusNode01)

After the drive and user gates were aligned with the tenant gate, only
the affected suites were re-run:

| Suite | Result |
|---|---|
| `just check` | clean |
| `just test` (unit) | 1,737 passed, 3 ignored |
| `just test-integration` filtered to the touched code (`version_room`, `tenant_quota`, `file_version`, `file_blob_write`, `owner_departure`, `storage_usage`, plus `multi_tenant_db_isolation`) | 41 + 1 passed |
| `tests/api/run.sh` selecting `quota file_versions owner_departure put_gaps patch_consistency chunked_upload storage_cleanup` | 18 files, 514 requests, 0 failures; storage cleanup: every consistency job clean |
| `tests/multitenant/run.sh` | PASS |

`file_versions_quota_gates.hurl` was also run against the code with the
fix disabled: every one of its write doors returned 507.

### Follow-ups

Left as they are in phase B, by decision or for lack of one:

- **Files with no folder.** `PUT /api/files/{id}/move` still accepts
  `folder_id: null`, and no listing returns such a file. After a
  handover it travels in the drive unseen, reachable by id only, and it
  blocks deleting the drive (the drive-delete guard counts it). Left as
  is by review decision (2026-12-06); either refuse the null move or list
  such files. `storage_cleanup_check.sh` deletes them before draining a
  drive.
- **Transfer now and shared drives.** "Transfer now" moves the user's
  personal drives only; custody of a shared drive the user alone owned
  stays custody until reactivation, and becomes ownership only at
  delete. A handed-over drive is a personal drive: one owner, no
  membership API, deletable only once empty.
- **No successor picker in the web UI.** The successor is named through
  the API (`successor_id`) only; the admin UI deletes and deactivates
  with the default successor, the acting admin.
- **The delta-upload door is not in `file_versions_quota_gates.hurl`.**
  It calls the same gate functions as the six doors there, so the fix
  covers it; its wire protocol needs a block-signature exchange the
  file does not set up.

The empty-drive question is settled: completely empty drives are
removed at delete, confirmed by Coleman 2026-12-06 (Phase B decisions
above).

## Phase A results

| Requirement | Result | Evidence |
|---|---|---|
| Every content change keeps the replaced bytes as a version | Pass | `file_blob_write_repository.rs` `content_provenance_tests` (overwrite, same-content rewrite keeps none, failed compare-and-swap keeps none, versioning off keeps none) |
| History, byte-exact download, restore keeps file id and permissions | Pass | `tests/api/file_versions.hurl` (restore keeps id and grants; viewer can list and download, 403 on restore and delete) |
| Per-file cap and age retention | Pass | `the_per_file_cap_keeps_the_newest_versions`; `file_versions_retention` job (hourly, `OXICLOUD_FILE_VERSIONS_*`) |
| Quota: versions count, oldest pruned, save not refused | Pass | `tests/api/file_versions_quota.hurl` (100-byte quota, three saves, current content intact, counter reconciles to 84) |
| Ref-counting and GC know about versions | Pass | `file_versions` registered as a blob reference source; golden SQL tests for reap, page and repair statements updated; delete trigger decrements the blob |
| Tenant isolation | Pass | `tests/multitenant/12_versions.hurl` (every door 404s across tenants, B's file with A's version id refused, A's token on B's host 401, A deleting its version leaves B's identical bytes); DB checks in `tests/multitenant/run.sh`; `tests/multi_tenant_db_isolation.rs` steps 8–9 (every app table tenant scoped or on the platform list; every FK between tenant tables includes `tenant_id`) |

### Regression run (2026-12-06, cloud container)

| Suite | Result |
|---|---|
| `cargo fmt --all --check`, `cargo clippy --all-features --all-targets -D warnings` | clean |
| Unit (`--features dev --lib --bins`) | 1,724 passed, 3 ignored |
| Integration (`--features dev,integration_tests`) | lib 1,826 passed; 13 failed, all testcontainers external-mount tests that need a Docker daemon (same 13 as the M0 baseline); `multi_tenant_db_isolation` passed |
| Hurl API (`tests/api/run.sh`, Hurl 8.1.0) | 161 of 162 files, 3,595 requests; the one failure is `backend_consistency_azure.hurl` (needs the Azurite emulator, same as M0) |
| API phases after the main batch | `refcount_cascade thumb_import_check rechunk_legacy_check storage_cleanup_check rt_bus_check opaque dpop auth_email_verified_required`: all passed |
| Multi-tenant gate (`tests/multitenant/run.sh`) | PASS, including `12_versions.hurl` and its DB checks |
| Frontend (`npm run check`, `npm run test:unit`, Node 26.14) | clean; 1,159 passed, 2 skipped |
| OpenAPI | spec and TS SDK regenerated (`OXICLOUD_VERSION=0.10.1`); policy check: "macro and policy agree on every operation" |

Not run: Nextcloud desktop client, WebDAV litmus, CalDAV and Playwright
suites (Docker or blocked in multi-tenant mode). WebDAV and Nextcloud
saves reach versions through the same `swap_blob_hash`; their own version
surfaces are phase E.

Commands (cloud container, PostgreSQL 16 on 5433, no Docker):

```bash
cargo test --features dev --lib --bins                       # unit
cargo test --features dev,integration_tests --lib --bins --tests  # integration
tests/api/run.sh file_versions                               # Hurl, versions
tests/multitenant/run.sh                                     # two-tenant gate
```
