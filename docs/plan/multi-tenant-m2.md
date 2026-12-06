# Multi-tenant fork — M2 plan and results (file platform)

Status: phase A done on branch `claude/project-thread-dg1wv6` (based on
fork `main` 7722295, the M1 merge). Phases B–E not started.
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
