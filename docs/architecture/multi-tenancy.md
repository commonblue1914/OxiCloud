# Multi-Tenancy

> Status: **M2, experimental.** Off by default. Single-tenant installs see
> no behaviour change; every existing row belongs to the default tenant.
> Design history and the rejected alternatives: `docs/plan/multi-tenant-m0-inventory.md` § 6.

One OxiCloud server can serve several **tenants** — separate organisations
with their own users, files, shares and jobs — on one database and one
storage directory. A tenant is chosen by the request's **hostname**. Nothing
of one tenant is visible to another through any door the server keeps
open in this mode.

## Switching it on

| Variable | Meaning |
|---|---|
| `OXICLOUD_MULTI_TENANT=true` | Multi-tenant mode. Strictly parsed: anything other than `true/1/yes/on` or `false/0/no/off/""` refuses to boot. |
| `OXICLOUD_DB_MIGRATION_CONNECTION_STRING` | The **owning** role. Migrations run as it, and it grants the runtime role DML at every boot. |
| `OXICLOUD_DB_CONNECTION_STRING` | The **runtime** role. Must own no tenant-scoped table, must not be superuser, must not have `BYPASSRLS`. |
| `OXICLOUD_DEFAULT_TENANT_HOSTNAMES` | Hostnames of the default (platform) tenant, registered at boot. |

Boot refuses multi-tenant mode unless all of these hold (`db.rs::verify_multi_tenant_database`):
PostgreSQL 15+, a runtime role that row-level security binds, an empty
tenant setting that reads as "no tenant", and storage that is **local and
unencrypted** (`di.rs`). The refusals are loud on purpose: a deployment that
could not keep tenants apart must not start in a mode that promises it.

## The one rule: a task runs for exactly one tenant, or for none

`common::tenant_context` holds the tenant of the current tokio task
(`task_local`). Everything else derives from it:

- `scope(t, fut)` runs `fut` for tenant `t`. `current()` answers it.
- **No fallback in multi-tenant mode.** Outside a scope `current()` is
  `None`, and `None` reaches nothing: no rows, no blob namespace, no token
  minting. Single-tenant mode answers the default tenant everywhere.
- `tenant_context::spawn` carries the tenant into a new task. A plain
  `tokio::spawn` drops it — and then fails **closed** (sees nothing), never
  open. Request-path spawns use `tenant_context::spawn`.
- `platform_scope(fut)` is for system sweeps that are pure SQL over rows
  that already exist (folder etag flush, session last-seen, liveness
  gauges, search janitor). It sees every tenant's rows but has no tenant:
  it cannot reach a blob or mint a token.

## Requests: hostname → tenant

`interfaces/middleware/tenant.rs`, installed in `main.rs` only in this mode.

- `Host` → `auth.tenant_hostnames` (cached 15 s, negative answers too).
  Unknown host → **421**. Suspended tenant → **403**.
- The handler **and the response body** run inside the tenant's scope
  (`TenantScopedBody`), because a streamed download polls after the
  handler returns.
- **Deny by default:** only an allowlist of `/api` areas is served
  (auth, files, folders, uploads, drives, trash, recent, favorites, grants,
  users, shares, config, status, i18n, plus GET-only group and contact
  search, and under `/api/s/{token}` exactly the link landing, the
  password check and the drop upload), and the file-sync doors listed
  under [WebDAV and Nextcloud clients](#webdav-and-nextcloud-clients-m2-phase-e).
  Everything else answers 404 with audit `tenancy.surface_blocked`.
- A `COPY` or `MOVE` whose `Destination` names another host is refused
  with 502 (RFC 4918 § 9.8.4; audit `tenancy.request_rejected`, reason
  `destination_on_other_host`). The handlers read only the destination's
  path, so without this a move "to tenant B" was carried out inside
  tenant A and reported as done.
  `/api/setup`, `/api/admin/*` (except users, sessions and
  `/api/admin/tenant`) and `/api/platform/*` are the default tenant's
  only.
- Features that are not tenant-isolated yet are **forced off** in config
  (`AppConfig::apply_multi_tenant_feature_limits`): music, photos,
  places, faces, video thumbnails, external mounts, CalDAV, CardDAV,
  calendars, message bus, markdown collaboration, WOPI. Also off: ZIP /
  batch download (through a public link too), content-hash lookups and
  magic-link invitations.
- Public links and upload-only drops are served (M2 phase C) but are
  **off per tenant until its administrator enables them**; see
  [Public links](#public-links-and-drops-m2-phase-c).
- Resumable uploads (tus, `/api/uploads/tus`) are served (M2 phase D);
  see [Resumable uploads](#resumable-uploads-m2-phase-d).

## Credentials

- An access token carries `tid` (omitted for the default tenant, so
  existing tokens stay valid). `JwtService::validate_token` rejects a
  token whose tenant is not the request's — one check that covers every
  door that validates a token (Bearer, cookie, refresh). Audit:
  `tenancy.cross_tenant_rejected`, reason `token_of_other_tenant`.
- Minting outside a tenant scope is refused in multi-tenant mode.
- App passwords (Basic auth) and Login Flow v2 are per tenant; see
  [WebDAV and Nextcloud clients](#webdav-and-nextcloud-clients-m2-phase-e).
- Live per-request user flags (`get_user_flags`) answer NotFound for a
  user of another tenant, and revoke a token whose user's **membership**
  (`auth.tenant_memberships.state`) is no longer active. Login and refresh
  check membership too.

## Database

Migration `20261206000000_tenants.sql`.

- `auth.tenants`, `auth.tenant_hostnames`, `auth.tenant_memberships`.
  The default tenant is `00000000-0000-4000-8000-000000000001`.
- Every tenant-owned table gets `tenant_id NOT NULL`, defaulting to
  `auth.current_tenant_id()` for new rows. Uniqueness that was global
  (usernames, blob hashes, manifests, one active run per job…) is now per
  tenant. Foreign keys between tenant-owned tables are **composite**
  `(id, tenant_id)`, so a reference across tenants is a constraint
  violation (23503), not a policy question. `storage.role_grants`, whose
  parties are polymorphic, has a trigger that raises the same error.
- **Row-level security**, policy `tenant_isolation`:
  `tenant_id = auth.current_tenant_id() OR auth.in_platform_scope()`, for
  both reads and writes. `ENABLE`, not `FORCE`: the owning role must see
  every tenant so a data migration never silently processes one.
- `auth.current_tenant_id()` reads the connection setting
  `oxicloud.tenant_id`: unset → default tenant (single-tenant installs),
  `''` → NULL (no tenant: matches nothing), `'*'` → NULL but
  `in_platform_scope()` is true.
- **Every pool checkout rewrites the setting** from the acquiring task
  (`db.rs`, `before_acquire`), including to "none". A pooled connection
  therefore never carries the previous task's tenant. Cost: one round
  trip per checkout, multi-tenant mode only.

## Storage

`TenantRoutedBlobBackend` wraps the configured backend:

- default tenant → the existing backend, existing paths (no byte copy on
  upgrade);
- any other tenant → `<storage>/.tenants/<tenant-id>/.blobs/…`, created on
  first use;
- no tenant → error and audit `tenancy.blob_access_without_tenant`.

Routing happens **when the future is polled**, not when the method is
called, so a future built before entering a scope still lands in the
right namespace. Identical content uploaded by two tenants is two blobs;
deleting one leaves the other.

## Background jobs

The scheduler runs every registered job **once per active tenant**, each
under that tenant's scope (`scheduler::engine::run_per_tenant`); suspended
tenants are skipped, and a failure in any tenant fails the run.
`jobs.recoverable_runs`, `jobs.run_findings` and
`storage.pending_actions` are tenant-scoped, so cleanup in one tenant
(trash purge → blob GC → `backend_reclaim` unlink) never sees another's
rows or files.

## File versions (M2)

File versions (`docs/architecture/file-versions.md`) are tenant-isolated and
stay **on** in multi-tenant mode. `storage.file_versions` is tenant-scoped
like `storage.files` (RLS `tenant_isolation`, composite FK
`(file_id, tenant_id)`), and a version's blob reference lives in the same
tenant blob namespace as the file it came from. The version endpoints sit
under `/api/files/*`, which the allowlist already serves.

## Tenant quotas (M2 phase B)

The platform operator can give a tenant a storage quota
(`PUT /api/platform/tenants/{id}/quota`); it counts the tenant's files
and versions, refuses writes past it (507, audit
`tenancy.quota_exceeded`) and prunes the tenant's oldest versions rather
than refuse a save. The tenant's administrators read it at
`GET /api/admin/tenant/storage` on their own hostnames. The counters
(`storage.tenant_usage`) are tenant-scoped with RLS and exist only while
a quota is set. Details: [Storage Quotas](storage-quotas.md#tenant-quota).

## Owner departure (M2 phase B)

When a tenant admin deactivates or deletes a user, the user's files stay
in the tenant: deactivation gives a successor custody, delete or
"transfer now" hands the personal drives over whole (a completely empty
one is removed at delete instead). The successor must
be a user of the same tenant — RLS hides every other tenant's users, so
one from elsewhere is refused as unknown — and the custody records
(`storage.owner_departure_grants`) are tenant-scoped with composite
foreign keys to `auth.users (id, tenant_id)`. The same applies in
single-tenant mode. Details: [Owner Departure](owner-departure.md).

## Public links and drops (M2 phase C)

A link's token opens only on its own tenant's hostnames; on any other it
answers like an unknown token (404; audit `share.access_rejected`,
reason `token_of_other_tenant`). The visitor session and the unlock
cookie carry the tenant and are ignored elsewhere. The link tables
(`storage.shares`, `share_drops`, `share_drop_uploads`,
`tenant_link_policies`) are tenant-scoped with RLS. Each tenant's
administrators switch links and drops on and set the rules at
`GET/PUT /api/admin/tenant/link-policy`; the default in this mode is
off. An anonymous drop upload runs in the tenant's scope through the
normal upload path, so it lands in the tenant's blob namespace and counts
on its quotas. Details: [Public Links and Drops](public-links-and-drops.md).

## Resumable uploads (M2 phase D)

An upload exists only in the tenant it was created in, and only for its
creator. Its row (`storage.resumable_uploads`) is tenant-scoped with RLS
and tied to the creating user by a composite foreign key. On another
tenant's hostname the upload's id answers like an id nobody has (404;
audit `tus.access_rejected`, reason `upload_of_other_tenant`, found by
a lookup that runs after the answer is decided). The bytes of an
unfinished upload sit inside the tenant's storage root
(`<storage>/.tenants/<tenant-id>/.uploads/tus/`); the finished file
goes through the normal upload path into the tenant's blob namespace
and counts on the user, drive and tenant quotas, which are checked when
the upload is created and again when it completes. Unfinished uploads
live 24 hours and can be bounded per user and per tenant
(`OXICLOUD_TUS_MAX_INFLIGHT_BYTES_PER_USER`, `..._PER_TENANT`; no cap
by default, as in OpenCloud). A tenant's administrators list and clear
them under `/api/admin/tenant/uploads`, and the
expiry job runs once per tenant under that tenant's context. Details:
[Resumable Uploads and Conflict Handling](resumable-uploads.md).

## WebDAV and Nextcloud clients (M2 phase E)

`/webdav` follows `OXICLOUD_ENABLE_WEBDAV` as in single-tenant mode, and
the Nextcloud API `OXICLOUD_ENABLE_NEXTCLOUD` (off by default). With the
second on, `OXICLOUD_MULTI_TENANT` serves the file-sync part of it and
nothing else.

| Open on every tenant's hostname | Still 404 |
|---|---|
| `/webdav`; `/status.php`; `/remote.php/webdav`; `/remote.php/dav/{files,uploads,trashbin,versions,avatars}`; `/ocs` capabilities, user, users, app password, notifications, recommendations, sharing, search; `/index.php/{204,login/v2,core/preview,avatar}`; `/login/v2`; `/api/auth/app-passwords`, `/api/auth/pending-flow` | `/caldav`, `/carddav`, `/remote.php/dav/{calendars,addressbooks,principals}`, `/.well-known/{caldav,carddav}`, any other `/remote.php`, `/ocs` or `/index.php` path, `/public.php`, `/ocm`, `/wopi` |

**Why calendars and contacts stay off.** Their tables carry `tenant_id`
and RLS, but the doors were not walked: discovery under `/.well-known`,
principal URLs, shared calendars and their sync collections each need the
same review the file doors got here. Not trivially contained, so not done.

### Client credentials

Two tenants can each have an `owner`, so nothing may be keyed by username
alone.

| State | Key |
|---|---|
| App password lookup | the request's tenant, by RLS |
| Verification cache (300 s) | tenant + username + secret |
| Failed-login lockout | tenant + username + client address |
| Pending Login Flow v2 pairings | the tenant that started it; also a cap per tenant, so one tenant cannot use up the table |
| Back-off of a client that keeps failing (429) | tenant + client address + user agent |

An app password of tenant A on B's hostname is refused exactly like one
nobody has: 401, audit `auth.login_rejected`, reason
`credential_of_other_tenant`. That line names the 8-character prefix only
when the secret MATCHED a stored credential. A secret that matched none
(`unknown_app_password`) is most likely the user's account password typed
into a client, and no part of it is logged. Nor is a pairing's token:
whoever holds the poll token can collect the app password.

A pairing started on A cannot be described, granted, denied or polled on
B: 404, audit `nc_login_flow.rejected`, reason `flow_of_other_tenant`.
The attempt does not consume it. The URLs handed to the client (login
page, poll endpoint, `server`, theming) are built from the hostname the
request came in on (`tenant_context::base_url_here`), not from the
instance's one base URL.

### Ids, paths and state

- **Numeric file ids** come from one sequence for the whole server, so a
  neighbour's id is easy to guess. On `versions/{id}` and
  `core/preview?fileId=` a foreign id answers like an unknown one. So do
  trash item ids and the folder id in a `user~{folder}` drive marker.
  Audit `nc.object_rejected`, reasons `unknown_object`, `not_accessible`,
  `object_of_other_tenant`, with the door in `door`.
- **WebDAV locks** are held in memory per drive and path. They were keyed
  by path alone, so two users' (and two tenants') files at the same path
  locked each other out, in single-tenant mode too.
- **Chunked uploads** (`/remote.php/dav/uploads/{user}/{session}`) are
  staged in `<storage>/.tenants/<id>/.uploads/nextcloud/`. The default
  tenant keeps its existing directory. A session nobody has written to for
  24 hours is removed by the `resumable_uploads_expiry` job.
- **A chunked upload is stored only when it is whole.** The final `MOVE`
  compares the chunks with the client's `OC-Total-Length` (400 on a
  mismatch, as in Nextcloud). Without that header the client is taken at
  its word, except that a session without any chunk does not empty a file
  that has content. Audit `upload.assembly_rejected`, reasons
  `size_mismatch`, `no_chunks`, `unknown_session`. The chunks stay, so the
  client can send the missing one and `MOVE` again.

### Nextcloud file versions, tus, quotas

- `/remote.php/dav/versions/{user}/versions/{fileid}` serves the history
  of [File Versions](file-versions.md#nextcloud-clients).
- `files.tus_support` is advertised and a tus creation `POST` to a WebDAV
  folder URL works: [Resumable Uploads](resumable-uploads.md#tus-on-the-webdav-path).
- `quota-available-bytes`, `quota-used-bytes` and the OCS `quota` block
  report the smallest of the drive's, the user's and the tenant's room.
  The gates are the ones every other door uses, so a write past any of
  them is 507.

## Search (M3 phase A)

`GET /api/search`, `GET /api/search/suggest`, the Nextcloud unified
search (`/ocs/v2.php/search`) and the Nextcloud `d:searchrequest` are
served in multi-tenant mode; all of them go through `SearchService`.

- **Names** come from SQL over `storage.files` and `storage.folders`,
  under row-level security like every other listing.
- **Content** comes from the one Tantivy index of the server. Every
  document carries its file's `tenant_id`, and every query is
  `Must`-scoped to the request's tenant before the drive filter and the
  grant re-check (`tantivy_content_index.rs`). A task with no tenant
  finds nothing. Content-only hits are then hydrated through SQL under
  row-level security, so a stale or foreign id drops out there too.
- **Indexing.** `ContentIndexWorker` lists the active tenants with queued
  rows (platform scope, pure SQL) and drains each one inside its own
  scope: its queue rows, its files, its cached text
  (`storage.blob_extracted_text`, keyed by tenant and hash) and its blob
  namespace. Suspended tenants are skipped and keep their rows. The queue
  triggers copy the file row's tenant into the queue row.
- The results cache is keyed by user id, which is unique across tenants;
  flushing it (`DELETE /api/admin/search/cache`) stays a platform-tenant
  operation.
- When tenant deletion is built, it must also delete the tenant's index
  documents (one `delete_term` on `tenant_id`); until then a file's own
  delete removes its document.

## OCR (M3 phase B)

OCR through Apache Tika is a server add-on (`OXICLOUD_CONTENT_EXTRACTOR=tika`)
with a per-tenant switch on top: `GET`/`PUT /api/admin/tenant/ocr`, any
administrator of the tenant, stored in `storage.tenant_ocr_settings`
under row-level security. It is off for every tenant until its
administrators turn it on; a single-tenant install defaults to on. The
worker reads the switch inside the tenant's scope before sending any of
that tenant's files, and Tika's text is cached per tenant like the
built-in extractor's. Turning it on queues the tenant's existing files
once. Details: [Content Extraction and OCR](/architecture/content-extraction).

## Tenant administration

`/api/platform/tenants` (default tenant, Owner role, admin scope):
list, create (tenant + hostnames + first owner, atomically from the
caller's view: if owner creation fails the tenant is left suspended and
the error says so), suspend, activate, and the storage quota
(`/{id}/quota`, `/{id}/storage`). The default tenant cannot be
suspended. Tenant admins manage their own users and sessions through the
existing `/api/admin/users` and `/api/admin/sessions` (which includes
naming a successor and `POST /api/admin/users/{id}/handover`), and read
their storage at `/api/admin/tenant/storage`, and set their link policy
at `/api/admin/tenant/link-policy`.

## Known limits (M1)

- Local, unencrypted storage only. Backend migration and storage admin
  tools are not tenant-aware and stay default-tenant only.
- Granting to the "all internal users" group fails outside the default
  tenant (the group row is the default tenant's).
- A hostname or tenant state change takes up to 15 s to reach other
  server processes (host cache TTL).
- Everything in the forced-off feature list above.
- A public-link token is unique across the whole server, not per tenant.
- Pending Nextcloud pairings, WebDAV locks and the app-password cache are
  held by one server process: several processes need sticky routing
  ([Where authentication state lives](auth-state-storage.md)).
- Mails that carry a link (login help, for example) still use the
  instance's base URL, not the tenant's hostname.
- A read link's open visitor session outlives a password change until
  the session expires (8 h); revoking the link ends it at once.

## Tests

| What | Where |
|---|---|
| Two tenants end to end: upload, list, share, download, cross-tenant refusals, disabled surfaces, cleanup isolation, revocation of each credential type, suspended membership | `tests/multitenant/run.sh` (Hurl + DB/disk checks) |
| Runtime role + one-connection pool: missing/stale context sees nothing, foreign writes refused, cross-tenant FK rejected; every app table is tenant-scoped or on the platform list; every FK between tenant tables carries `tenant_id` | `tests/multi_tenant_db_isolation.rs` (`--features integration_tests`) |
| File versions across tenants: every version door 404s across tenants, mixed file/version ids refused, deleting one tenant's version leaves the other's identical bytes | `tests/multitenant/12_versions.hurl` + DB checks in `run.sh` |
| Tenant quota and owner departure: a fresh tenant's quota refuses a write and prunes history instead of refusing a save, lifting it lifts the refusal, other tenants unaffected, no platform API on a tenant hostname; a successor from another tenant refused, another tenant's admin cannot act on the user, custody records and handed-over drives stay in the tenant, refusals audited | `tests/multitenant/40_tenant_quota_and_departure.hurl` + DB and log checks in `run.sh` |
| Tenant quota counters: triggers keep them in step, pruning takes the oldest versions and never a file, recompute repairs drift, another tenant's writes leave them alone | `tenant_quota_pg_repository.rs` (`--features integration_tests`) |
| Public links and drops: one tenant's token, visitor session and unlock cookie refused on the other's hostname exactly like an unknown token; links off by default and closed again when the admin switches them off; a drop's file, blob and provenance rows land in its own tenant; audit reasons present, no full token in the log | `tests/multitenant/50_links_and_drops.hurl` + DB, blob and log checks in `run.sh`; `multi_tenant_db_isolation.rs` step 10 |
| WebDAV and the Nextcloud API on two tenants with the same user name, paths and upload ids: app passwords, pairings, locks, chunk sessions, versions, trash ids, drive markers and tus uploads of one tenant unknown on the other; destinations on another host refused; tenant quota reported and enforced; a deactivated user's client shut out; chunks staged per tenant; no part of an unmatched password in the log | `tests/multitenant/70_webdav_and_nextcloud.hurl` + DB, disk and log checks in `run.sh`; `multi_tenant_db_isolation.rs` step 11 |
| An abandoned chunked upload of one tenant removed, another tenant's current one kept | `tests/multitenant/72_chunk_session_expiry.hurl` + disk checks in `run.sh`; unit test in `nextcloud_chunked_upload_service.rs` |
| `/webdav/` listing every drive at its root: each tenant's own drives only, the same drive name in two tenants kept apart, app passwords valid after a restart | `tests/multitenant/71_webdav_drive_root.hurl` |
| Search on two tenants with the same words in names and content: each sees only its own files, names, snippets, counts and suggestions; another tenant's file id is never a hit | `tests/multitenant/80_search.hurl` + index checks in `run.sh`; unit tests in `tantivy_content_index.rs` |
| Context rules, routing, hostname parsing, allowlist | unit tests in `tenant_context.rs`, `tenant_routed_blob_backend.rs`, `tenant_ports.rs`, `middleware/tenant.rs` |
