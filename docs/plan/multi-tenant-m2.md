# Multi-tenant fork — M2 plan and results (file platform)

Status: phase A merged (fork `main` 4954fdd). Phase B done on branch
`claude/project-thread-dg1wv6`, uncommitted, awaiting review. Phases C–E
not started.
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
