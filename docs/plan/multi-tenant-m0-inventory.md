# Multi-tenant fork — M0 code map, surface inventory and baseline

Status: M0 evidence, written 2026-12-06. This is the input to the M1
(tenant isolation) design. It records what the code does today, not what M1
will make it do. "Intended M1 disposition" is a proposal until reviewed.

M1 outcome: implemented as described in
[`docs/architecture/multi-tenancy.md`](../architecture/multi-tenancy.md);
gate evidence in [`multi-tenant-m1-results.md`](multi-tenant-m1-results.md).

## 1. Base and ancestry

| Fact | Value | How verified |
|---|---|---|
| Fork | `commonblue1914/OxiCloud`, parent `AtalayaLabs/OxiCloud` | `gh api repos/commonblue1914/oxicloud` |
| Fork `main` | `22fb97168b9a433be5a83ff5db2c8fdc839fd21c` (2026-12-03) | `git log -1` |
| Upstream `main` | same commit | `git ls-remote https://github.com/AtalayaLabs/OxiCloud.git refs/heads/main` |
| Pinned tag `v0.10.1` | `bf1b8081289c57c2b9f88eed7c309118efd6c2f5` | `git ls-remote … refs/tags/v0.10.1` |
| Tag is an ancestor of fork `main` | yes, fork is 377 commits ahead, 0 behind | `git merge-base --is-ancestor`, GitHub compare API |
| Fork-only work | none — every commit past the tag is an upstream commit | fork head == upstream head |
| Work branch | `claude/project-thread-ic6zpk`, created from fork `main` | local, nothing committed |

**Decision (Coleman, 2026-12-06): M1 builds on fork `main` (22fb971), not on
the v0.10.1 tag.** v0.10.1 remains the legacy-upgrade fixture. What `main`
adds over the tag that M1 depends on: the declarative route policy engine
(`GatedRouter`, `policy_router.rs`, `policy_declarations.rs`,
`x-oxicloud-policy` on every OpenAPI operation), credential scopes and
session elevation, the app-password lifecycle, session revocation columns,
and the sync change logs. 16 migrations were added after the tag.

## 2. How a request reaches data today

There is no tenant concept anywhere in the code or schema (the word
"tenant" appears only in the job scheduler, meaning "a registered job").
One deployment is one organization.

1. **Routing.** `src/main.rs` assembles one Axum router: `/api` (a
   `GatedRouter`, every operation carries a declared policy), then WebDAV,
   CalDAV, CardDAV, the Nextcloud-compatible tree, WOPI, `/api/rt/ws`,
   magic-link pages, health and the SPA, all mounted beside it. `/metrics`
   is a separate optional listener (`metrics_listen`), unauthenticated.
   The `Host` header plays no part in routing. `OXICLOUD_BASE_URL` is one
   value for the whole server.
2. **Authentication** (`interfaces/middleware/auth.rs::auth_middleware`):
   Bearer JWT, then HTTP Basic with an app password, then the HttpOnly
   session cookie, then the `oxi_shares` cookie (a signed "share ring" that
   makes the caller an anonymous visitor). All are signed or verified with
   one server-wide secret. JWT claims carry user id, role, scope, session id
   — nothing that names an organization. Four paths authenticate without
   the shared extractors (`src/AGENTS.md` § AuthZ enforcement points): the
   admin middleware, the three DAV handlers, `POST /api/auth/refresh`, and
   the WebSocket upgrade.
3. **Gate and scope** (`interfaces/middleware/policy.rs`): per-operation
   policy `{principal, role, scope}`. 258 REST operations are declared.
4. **Grant** (`application/ports/authorization_ports.rs`,
   `infrastructure/services/pg_acl_engine.rs`): `authz.require(subject,
   permission, resource)` in the service layer, resolved from
   `storage.role_grants` plus folder ancestry, drive membership and group
   membership.
5. **Data.** Repositories hold one shared `PgPool` and run about 900
   `sqlx::query` call sites, almost all directly on the pool in autocommit.
   Only 29 places open a transaction. One database role does everything: it
   owns the tables, runs the migrations at boot, and serves requests.
6. **Bytes.** File content is content-addressed: `storage.blobs.hash`
   (BLAKE3) is the primary key, object key is `.blobs/<xx>/<hash>.blob`
   (local) or the hash (S3/Azure). Identical bytes from any two users are
   one blob with a shared reference count.

## 3. Surface inventory

Legend for the last column: **Scope** = make tenant-aware and keep enabled
in the M1 slice; **Block** = refuse server-side whenever more than the
default tenant exists, until it passes isolation tests; **Validate** =
likely safe once its parent is scoped, but must be proven before it is
called supported.

### 3.1 HTTP surfaces

| Surface (ops) | Actor | Resource owner | Tenant decision today | Storage / DB path | Intended M1 disposition |
|---|---|---|---|---|---|
| Local login, refresh, logout, sessions `/api/auth/*` (40) | public → user | `auth.users`, `auth.sessions` | none; username and email are unique server-wide | `auth.users`, `auth.sessions` | **Scope** — tenant from registered hostname, session bound to tenant and membership |
| Setup, registration, config `/api/setup`, `/api/auth/register`, `/api/config` | public | server | none; one owner per server (`idx_users_single_owner`) | `auth.users`, `auth.admin_settings` | **Scope** config and registration per tenant; setup stays platform-level |
| OPAQUE login `/api/auth/opaque/*` | public → user | `auth.users` | none | `auth.users` + in-process exchange cache | **Block** |
| OIDC `/api/auth/oidc/*` | public → user | one global provider | none; email-based linking exists | env + `auth.admin_settings` | **Block** (M1 uses local accounts; OIDC needs issuer+subject and tenant-bound state) |
| Magic link `/api/auth/magic-link/*`, `/magic/v1/*` | public → user | `auth.magic_link_tokens` | none | DB + SMTP | **Block** |
| Device flow `/api/auth/device/*` | public → user | `auth.device_codes` | none | DB | **Block** |
| App passwords (REST management + Basic auth everywhere) | user | `auth.app_passwords` | none; 300 s in-process verification cache | DB + moka | **Block** (only DAV and sync clients need them) |
| Files, folders, uploads, chunked uploads `/api/files`, `/api/folders`, `/api/uploads` (32) | user, visitor on 7 GETs | drive (via `drive_id`) | grant check only | `storage.files`, `storage.folders`, `storage.blobs`, `.uploads/` scratch | **Scope** — the M1 slice. Includes range downloads |
| Folder ZIP `/api/folders/{id}/download`, `/api/batch/*` (12) | user, visitor | drive | grant check only | reads many blobs | **Block** batch and ZIP until tested |
| Drives `/api/drives` (8) | user | drive | grant check only | `storage.drives` | **Scope** |
| Grants (user and group sharing) `/api/grants` (9) | user | resource owner | none; any user or group id on the server is a valid subject | `storage.role_grants` | **Scope** — the M1 same-tenant share path |
| Recipient lookup `/api/users/{id}`, `/api/groups/search`, group CRUD (12) | user, admin | server-wide directory | none | `auth.users`, `auth.subject_groups` (name unique server-wide) | **Scope** |
| Public links `/api/shares`, `/api/s/{token}` (7) | user, public | share creator | none; token is global, ring cookie signed with the server secret | `storage.shares`, `role_grants` (subject `token`) | **Block** in M1 |
| Trash `/api/trash` (7) | user | drive | grant check only | `is_trashed` flags, `trash_items` view | **Validate** (restore across the boundary is a named test) |
| Dedup probe `/api/dedup/*` (3) | user | global blob table | "caller holds a visible reference" | `storage.blobs` | **Block** — an existence oracle across tenants by construction |
| Delta upload | user | drive | grant check only | chunk index | **Block** |
| Search `/api/search` (2) | user | drive | filter by accessible drive ids | one Tantivy index for the server, `storage.blob_extracted_text` keyed by content hash | **Block** |
| Thumbnails and previews `/api/files/{id}/thumbnail/*` | user, visitor | content hash | grant check on the file | `storage.content_derived_blobs` keyed by source hash, moka cache | **Block** in M1 (derived data is shared by hash) |
| Photos, people, places, music, playlists (26) | user | user / drive | grant check only | `faces.*`, `audio.*`, `storage.content_metadata` (keyed by hash) | **Block** |
| Favorites, recent (8) | user | user | by user id | `auth.user_favorites`, `auth.user_recent_files` | **Validate** |
| Notifications (5) | user | user | by user id | `notif.notifications` | **Block** |
| Realtime `/api/rt/ws`, tickets | user | topic | per-topic authz; self-authenticates | in-process bus, `DashMap` tickets | **Block** |
| Calendars, address books REST (25) | user | owner user | grant check only | `caldav.*`, `carddav.*` | **Block** |
| WebDAV, CalDAV, CardDAV, `.well-known` | app password | drive / owner | hand-rolled extraction per handler | same as REST | **Block** |
| Nextcloud-compatible `/remote.php`, `/ocs`, `/status.php`, login flow v2 | app password | drive | own Basic-auth middleware; pending logins in process memory | + `storage.nextcloud_object_ids` | **Block** |
| WOPI `/wopi/*`, `/api/wopi/*` | WOPI token | file | token carries user, file, write bit — no organization | `storage.files`, locks | **Block** |
| Markdown collaboration (WebSocket frames) | user | file | per-file | `collab.doc_sessions` | **Block** |
| Admin `/api/admin/*` (59) | admin / owner | whole server | role only; sees every user, drive, job, setting | everything | **Block** for tenant users; platform operator only |
| External mounts | admin | server filesystem | role only | `storage.external_mounts`, host paths | **Block** |
| Plugins (WASM) | admin | server | role only | `.plugin-logs/` | **Block** |
| `/metrics` (own listener, opt-in), health | unauthenticated / operator | server | none | — | **Validate** (no per-tenant detail) |
| i18n, static SPA | public | none | not tenant data | files | leave as is |

### 3.2 Database tables

53 tables and 2 views after all 133 migrations (applied cleanly to
PostgreSQL 16.15). There are **0 row-level-security policies and 0
`SECURITY DEFINER` functions**; 41 functions, mostly triggers.

| Group | Tables | Ownership key today | M1 action |
|---|---|---|---|
| Identity | `auth.users`, `auth.sessions`, `auth.app_passwords`, `auth.device_codes`, `auth.magic_link_tokens` | user id; `username`, `email`, federation triple unique server-wide | add tenant id; uniqueness becomes per tenant; composite FKs to users |
| Groups | `auth.subject_groups`, `auth.subject_group_members` | group id; `name` unique server-wide | add tenant id; member and group must share it |
| Settings | `auth.admin_settings`, `storage.drive_policy_defaults` | global key | split into platform settings and per-tenant settings |
| Per-user lists | `auth.user_favorites`, `auth.user_recent_files`, `auth.user_files`, `notif.notifications` | user id | add tenant id via the user |
| File tree | `storage.drives`, `storage.folders`, `storage.files`, `storage.webdav_dead_properties`, `storage.file_attached_blobs`, `storage.file_content_touches`, `storage.nextcloud_object_ids` | `drive_id` on files and folders | add tenant id on drives, carry it down; composite FKs |
| Grants and links | `storage.role_grants`, `storage.shares` | polymorphic `(subject_type, subject_id, resource_type, resource_id)` with no FKs | add tenant id; subject and resource must share it |
| Content | `storage.blobs`, `storage.chunk_manifests`, `storage.pending_actions` | content hash only | key becomes (tenant, hash); independent reference counts |
| Derived by hash | `storage.content_derived_blobs`, `storage.content_metadata`, `storage.blob_extracted_text`, `audio.content_metadata` | content hash only | (tenant, hash), or blocked with their features |
| Queues | `storage.search_index_dirty`, `storage.tree_etag_dirty`, `storage.folder_sync_changes`, `storage.folder_sync_watermark` | file / folder id | carry tenant id |
| Calendar, contacts | `caldav.*` (6), `carddav.*` (6) | `owner_id` user | blocked in M1; tenant id later |
| Media | `faces.*`, `audio.playlists`, `audio.playlist_items` | user id | blocked in M1 |
| Mounts, collab | `storage.external_mounts`, `collab.doc_sessions` | admin / file | blocked in M1 |
| Jobs | `jobs.recoverable_runs`, `jobs.run_findings` | none | platform-owned; findings must not leak tenant detail to tenant users |

### 3.3 Background work (reached indirectly)

All jobs run as the server, across every user, on the maintenance pool.

| Family | Jobs | Tenant-sensitive effect | M1 disposition |
|---|---|---|---|
| Content lifecycle | `trash_cleanup`, `dedup_gc` (its tail step), `uploads_cleanup`, `file_touches_cleanup` | deletes files, decrements shared reference counts, deletes blobs | **Scope** — must prove A's cleanup leaves B intact |
| Usage | `usage_reconcile` | recomputes quotas | **Scope** |
| Credentials | `session_cleanup`, `app_password_cleanup`, `device_codes_cleanup`, `grant_cleanup` | deletes expired rows | **Validate** (global sweep by expiry is tenant-neutral) |
| Storage operations | `backend_migration`, `backend_rechunk`, `backend_reclaim`, `backend_rotate`, `backend_cache_cleanup` | rewrites every blob | **Block** in multi-tenant mode until the tenant namespace exists; then platform-only |
| Consistency | `blobs_`, `backend_`, `files_`, `folders_`, `drives_`, `drive_policies_`, `manifests_`, `satellites_consistency` | read-only findings over everything | platform-only |
| Search and media | content index worker, `content_rescan`, thumbnail and transcode imports, face indexing, metadata extraction | writes hash-keyed derived data | **Block** with their features |
| Sync and realtime | `sync_log_retention`, `tree_etag_flush`, `collab_idle_gc` | per-collection logs | **Block** with DAV / collab |
| Notifications | `notifications_cleanup`, `notify_selftest`, `ops_banner_expiry`, email and webhook sinks | sends to users | **Block** |
| Housekeeping | `job_runs_cleanup` | none | leave as is |

### 3.4 In-process state and caches

| State | Key | Risk across tenants | M1 disposition |
|---|---|---|---|
| File metadata and directory listing caches (moka) | file / folder id | a cached answer served without re-checking the caller's tenant | **Validate** with a cached-response test |
| Blob hash cache, on-disk blob cache | content hash | shared by hash | follow the blob key change |
| Thumbnail and transcode caches | hash / file id | shared by hash | blocked with previews |
| Basic-auth verification cache (300 s) | username + password | stale after revocation | blocked with app passwords |
| User flags / live-role cache | user id | revocation latency | **Validate** with the revocation test |
| Nextcloud pending logins, OPAQUE exchanges, realtime tickets | random token | none while blocked | blocked |
| Message bus topics | folder id, user id, job name | events reaching another tenant | blocked |

## 4. Findings that shape the M1 design

1. **The database layer has no place to carry a tenant.** About 900 query
   call sites run on a shared pool in autocommit; 29 use a transaction.
   "Set trusted tenant state per transaction and fail closed" cannot be
   added by editing a few central functions. This is the largest design
   decision in M1 and is taken first.
2. **One database role does everything.** Row-level security does nothing
   for a table owner unless forced. M1 needs a migration role and a
   separate runtime role without ownership, superuser or `BYPASSRLS`.
3. **Content is shared by hash.** Blobs, chunk manifests, thumbnails,
   extracted text and media metadata are all keyed by content hash alone, and
   `/api/dedup/*` answers "does this hash exist for me". Independent
   per-tenant ownership means a new key, not a filter.
4. **Grants are polymorphic with no foreign keys.** `role_grants` and
   `shares` reference subjects and resources by `(type, id)`. "Database
   relationships reject cross-tenant references" needs a tenant column plus
   triggers or per-type constraints, because a composite FK cannot target
   a polymorphic id.
5. **Drives are the natural file boundary.** Files and folders already
   carry `drive_id`, name uniqueness is per drive, and search already
   filters by accessible drives. Tenant on the drive covers the file tree.
6. **A central gate already exists.** Every REST operation has a declared
   policy enforced by one router layer, and DAV operations are declared in
   `policy_declarations.rs`. "Block in multi-tenant mode" can be one more
   condition on that declaration rather than checks scattered in handlers.
7. **Four authentication paths bypass the shared extractors.** Tenant
   binding has to hold on the admin middleware, the DAV handlers, the
   refresh endpoint and the WebSocket upgrade too, or those surfaces stay
   blocked.
8. **Nothing identifies the organization in a credential.** JWTs, the
   share-ring cookie and WOPI tokens are signed with one secret and name no
   tenant. Existing sessions cannot be proven to belong to a tenant, which
   decides the "old sessions" question in the upgrade: bind them to the
   default tenant during migration, or invalidate and reissue.

## 5. Baseline

See § 7 for the environment. Results are for fork `main` (22fb971) with no
edits.

| Group | Command | Result |
|---|---|---|
| Format | `cargo fmt --all --check` | pass |
| Lint | `cargo clippy --all-features --all-targets -- -D warnings` | pass (needs the SPA built first: `--all-features` turns on `bundled-assets`) |
| Dev build | `cargo build --features dev --bin oxicloud` | pass, 12 min cold |
| Migrations | all 133 applied in order with `psql` to an empty PostgreSQL 16.15 database | pass |
| Unit tests | `just test` | 1,709 passed, 0 failed, 3 ignored |
| DB integration tests | `just test-integration` | 1,805 passed, **13 failed**, 3 ignored. All 13 are the external-mount tests, which start their own PostgreSQL through testcontainers and need a Docker socket. Environment, not code. |
| API (Hurl) | `just api-test` | 159 of 160 scenario files passed (3,547 requests). **1 failed**: `backend_consistency_azure.hurl`, which needs the Azurite emulator. Environment, not code. The failure stops the script before its later phases, so those were run separately: |
| API phases | `tests/api/run.sh refcount_cascade thumb_import_check rechunk_legacy_check storage_cleanup_check rt_bus_check opaque dpop auth_email_verified_required` | all passed, including 31 message-bus scenarios |
| Frontend | `npm run check`, `npm run test:unit` (Node 26.14) | pass; 1,159 tests passed, 2 skipped |
| Nextcloud desktop client | `just test-nextcloudcmd` | **not run**: builds a Docker image |
| OIDC, WebDAV litmus, CalDAV, Playwright e2e | `tests/oidc`, `tests/webdav`, `just test-caldav`, `just front-test` | **not run** in M0; none is on the M1 slice, all are blocked surfaces in multi-tenant mode. They will be run before any of those surfaces is re-enabled. |

Upstream builds and tests are clean at 22fb971. Every failure seen is
explained by a missing Docker daemon or Azure emulator.

## 6. Proposed M1 approach (for review)

The order is chosen so that every step leaves the single-tenant server
working exactly as upstream does, with the upstream suites still green.

1. **Multi-tenant mode switch.** `OXICLOUD_MULTI_TENANT` (default off).
   Off: one implicit default tenant, upstream behaviour unchanged. On: the
   surfaces marked Block in § 3 refuse server-side through one extra
   condition on the existing per-operation policy declaration, so a blocked
   surface cannot be reached by any door (REST, DAV, WebSocket).
2. **Tenant model.** `platform.tenants` (immutable UUID, slug, lifecycle
   state), `platform.tenant_hostnames` (registered host → tenant),
   `auth.tenant_memberships` (user, tenant, tenant role, state). Users,
   groups, drives, grants and links gain a `tenant_id`; uniqueness of
   username, email and group name becomes per tenant.
3. **Request binding.** The tenant comes from the registered `Host` (only
   honoured from a direct peer or a configured trusted proxy). Sessions
   gain a `tid` claim. The auth middleware — and the four paths that bypass
   it — require route tenant = credential tenant = live, active
   membership, and the tenant must be active. Mismatch or absence is a 404
   with an `audit` line.
4. **Database context without touching 900 call sites.** A tokio
   task-local carries the request's tenant. The pool's `before_acquire`
   hook writes it to the connection (`set_config('oxicloud.tenant_id', …)`)
   on every checkout, including the empty value when there is none, so a
   pooled connection can never carry a previous request's tenant. RLS
   policies on every tenant-owned table compare against that setting and
   return nothing when it is empty. Migrations run as an owner role; the
   server runs as a runtime role with no ownership, no superuser and no
   `BYPASSRLS`, with `FORCE ROW LEVEL SECURITY` on the tables. Cost: one
   extra round trip per pool checkout, to be measured against the 10k
   target.
5. **Content ownership.** `storage.blobs`, chunk manifests and pending
   actions are keyed by (tenant, hash) with independent reference counts.
   Object keys for new tenants live under a tenant prefix. The dedup probe,
   search, previews and media extraction stay blocked in multi-tenant mode
   for M1.
6. **Jobs.** Content-lifecycle jobs (trash cleanup, GC, upload cleanup,
   usage) iterate tenants with the context set per tenant. Corpus-wide
   storage jobs are platform-only and blocked while more than one tenant
   exists.
7. **Upgrade path.** Additive migrations create the default tenant and
   backfill `tenant_id` in resumable batches before the constraints are
   validated. Existing sessions, app passwords and share links already
   belong to the only organization there is, so they are bound to the
   default tenant rather than invalidated. Rehearsal: populate a v0.10.1
   fixture with synthetic data, back up database and blobs, upgrade,
   interrupt and resume, reconcile checksums, counts, references and
   grants, then restore from the backup and reconcile again.
8. **Evidence.** A Hurl scenario drives two tenants on one server through
   upload, list, share and download plus every cross-tenant probe in the
   M1 gate; Rust integration tests exercise RLS with the real runtime role
   and a reused pool.

## 7. Environment and prerequisites

- Cloud container: 4 cores, 15 GB RAM, Rust 1.97.0, Node 22.23 (CI pins
  Node 26.3), PostgreSQL 16.15 server binaries. CI's test database is
  PostgreSQL 18.2.
- **No Docker daemon.** `tests/common/spawn-db.sh` and `stop-db.sh` call
  `docker compose`. A stand-in script outside the repository maps those
  calls onto a disposable local cluster at `127.0.0.1:5433`
  (`oxicloud_test` / `oxicloud_test`), data under `/var/tmp/oxi-pg`. No
  repository file was changed for this.
- **No Azurite.** The `azurite` storage entry in `tests/common/server.env`
  has nothing behind it, so Azure-backed scenarios cannot pass here.
- Installed for the run: `hurl` 8.1.0, `just` 1.59.0, `xq` 1.3.0, `b3sum`
  1.2.0. All test endpoints are loopback: database on 5433, server on
  8087, WOPI mock on 9100, S3 stubs on unroutable or closed ports.
