# Multi-tenant fork — M1 results (tenant isolation + legacy upgrade)

Status: M1 evidence, 2026-12-06, on branch `claude/project-thread-ic6zpk`
(based on fork `main` 22fb971). Not committed. Design and behaviour:
[`docs/architecture/multi-tenancy.md`](../architecture/multi-tenancy.md).
Inputs: [`multi-tenant-m0-inventory.md`](multi-tenant-m0-inventory.md).

## Gate checklist

| M1 gate requirement | Result | Evidence |
|---|---|---|
| Two tenants on one server upload, list, share and download | Pass | `tests/multitenant/10_two_tenants.hurl` |
| No cross-tenant exposure by session, share credential, recipient lookup, file id, route or hostname | Pass | `10_two_tenants.hurl` (token, file id, user id, contacts, grant to other tenant's user, unknown host → 421); cookie on the wrong host → 401 (`run.sh`) |
| Disabled surfaces blocked server-side | Pass | `10_two_tenants.hurl`: WebDAV, NextCloud, status.php, search, shares, batch, register, app passwords, admin settings → 404/401 |
| DB isolation with the real runtime role and a reused pool; missing/stale context exposes nothing | Pass | `tests/multi_tenant_db_isolation.rs` (one-connection pools from `create_database_pools`, non-owner role). Shown to fail when the per-checkout reset is removed (stale tenant leaks) |
| DB relationships reject cross-tenant references | Pass | same test: composite FK (23503); grant to another tenant's group (23503) — shown to fail without `SECURITY DEFINER` on the grant trigger |
| Storage and jobs independent per tenant; same content in A and B; A's cleanup leaves B intact | Pass | `run.sh`: two blob rows, two files in separate namespaces; trash purge → GC (two passes) → `backend_reclaim` removes A's file only; B's verifies by BLAKE3 |
| Revocation test per supported credential type | Pass | `20_revocation.hurl`: logout (access + refresh), admin session revoke, user deactivate, tenant suspend; `30_membership.hurl`: membership suspend revokes a live token. App passwords and share links are refused in multi-tenant mode (pinned in `10`) |
| v0.10.1 fixture migrates to the default tenant with matching checksums and permissions | Pass | `tests/upgrade/run.sh` § 4 |
| Interrupted work resumes | Pass | `tests/upgrade/run.sh` § 3–4: SIGKILL inside the tenant migration, nothing left behind, restart completes |
| Clean restore demonstrated | Pass | `tests/upgrade/run.sh` § 6: pg_restore + storage tar, v0.10.1 serves the fixture again |
| Regression evidence with exact commands | Below | |

## Upgrade rehearsal (v0.10.1 → this branch)

Fixture (synthetic): 4 users, 9 files (identical content in two accounts,
a 3 MB CDC-chunked file and a near-copy sharing most chunks, an empty
file), folders, 1 user-to-user grant, 1 trashed file; 21 blob files.

- Migrations: 117 (v0.10.1) → 133 when killed → 134 after resume.
- Killed with SIGKILL while the tenant migration was blocked on a lock
  held by another session: no `_sqlx_migrations` row for it, no
  `auth.tenants`, no `tenant_id` column, data rows unchanged.
- After resume: row hashes of users, groups, drives, folders, files,
  blobs, manifests and grants equal the legacy snapshot (over the columns
  v0.10.1 has, excluding last-seen/GC timestamps); every row is the
  default tenant's; every user has an active membership; all 21 blob
  files are at the same paths with the same bytes; through the API, 8
  live files are byte-identical for their owners, the grantee reads the
  shared file, a non-grantee is refused, the trashed file is still in
  the trash.
- Same data in multi-tenant mode (split roles): serves on the platform
  hostname; a new tenant with its own `alice` cannot reach legacy files,
  and legacy `alice`'s password does not open the new tenant.
- Restore: database and storage from the backup match the snapshot;
  v0.10.1 serves them.

## Regression suites (same results as the M0 baseline)

| Suite | Result |
|---|---|
| `cargo fmt --all --check` | clean |
| `cargo clippy --all-features --all-targets -- -D warnings` | clean |
| Unit: `cargo test --features dev --lib --bins --tests` | 1,723 passed |
| Integration: `cargo test --workspace --features dev,integration_tests --tests` | 1,819 lib tests + the new isolation test passed; 13 failed, all Docker/testcontainers-only (no Docker daemon here, same 13 as M0) |
| Hurl API + WebDAV + OIDC (`just test-api`) | 159/160 API files; the one failure is `backend_consistency_azure.hurl` (needs Azurite, same as M0); WebDAV, drive-root, OIDC all pass |
| Frontend `npm run check` + `npm run test:unit` | clean; 1,159 tests passed |
| `tests/multitenant/run.sh` | PASS |
| `tests/upgrade/run.sh` | PASS |

## Commands

```bash
# build
cargo build --features dev --bin oxicloud

# multi-tenant gate (needs hurl, psql, b3sum; a PG superuser URL)
OXI_MT_PG_ADMIN_URL=postgres://oxicloud_test:oxicloud_test@127.0.0.1:5433/postgres \
  tests/multitenant/run.sh

# DB isolation with the runtime role (creates its own DB and roles)
DATABASE_URL=postgres://oxicloud_test:oxicloud_test@localhost:5433/oxicloud_test \
  cargo test --features dev,integration_tests --test multi_tenant_db_isolation

# legacy upgrade rehearsal
git worktree add --detach /var/tmp/oxi-v0101 bf1b8081289c57c2b9f88eed7c309118efd6c2f5
(cd /var/tmp/oxi-v0101 && CARGO_TARGET_DIR=/var/tmp/oxi-v0101-target \
   OXICLOUD_VERSION=0.10.1 cargo build --bin oxicloud)
V0101_DIR=/var/tmp/oxi-v0101 V0101_BIN=/var/tmp/oxi-v0101-target/debug/oxicloud \
  tests/upgrade/run.sh

# upstream suites
cargo fmt --all --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test --features dev --lib --bins --tests
just test-integration        # or the three steps in the justfile recipe
just test-api
(cd frontend && npm run check && npm run test:unit)
```

## Defects found and fixed during M1 (each pinned)

- Blob routing decided at call time, not poll time: a future built
  outside a tenant scope went to the default namespace.
  Pin: `tenant_routed_blob_backend::same_content_in_two_tenants_is_two_blobs`.
- Grant trigger ran under the caller's RLS, so another tenant's subject
  looked absent and was let through (once dangling ids were admitted to
  keep legacy behaviour). Pin: `multi_tenant_db_isolation` § 6b.
- Request-path spawns lost the tenant (recent-items writes failed RLS).
  Fixed by `tenant_context::spawn`; pinned in the context unit tests.
- ACL caches could carry a negative answer across tenants. Fixed in
  `pg_acl_engine.rs` (no negative caching / no cross-request batching in
  multi-tenant mode).

## Known limits carried into M2

See `docs/architecture/multi-tenancy.md` § Known limits: local
unencrypted storage only; the features switched off in this mode
(search, WebDAV/CalDAV/CardDAV, NextCloud API, WOPI, photos, music…);
"all internal users" group grants only in the default tenant; 15 s host
cache; tenant-unaware backend migration and storage admin.
