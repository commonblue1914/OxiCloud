# Public Links and Upload-Only Drops

> Status: **M2 phase C** of the multi-tenant fork. Applies to single-tenant
> installs too (where every default is "allowed", as before). The new code
> is in its own files (`link_policy_*`, `share_drop_*`), with the link
> rules in `ShareService`.
> Plan: [`../plan/multi-tenant-m2.md`](../plan/multi-tenant-m2.md).

A **public link** lets someone without an account open one file or folder
by a secret token (`/s/{token}`). A **drop** is a link with the
permission `upload_only`: the visitor can put files into one folder and
can do nothing else. Both were refused in multi-tenant mode in M1; this
page is how they became safe there.

## The rules

1. **A link belongs to one tenant.** Its token opens only on that
   tenant's hostnames. Anywhere else it answers exactly like a token that
   does not exist.
2. **Each tenant decides whether it has links at all.** In multi-tenant
   mode the answer is **no** until the tenant's administrator says yes.
3. **Every control is checked in the service** (`ShareService`,
   `ShareDropService`), never in a handler: expiry, password, permission,
   download limit, revocation, the tenant's policy.
4. **A drop visitor gets no credential and no grant.** There is nothing
   to list, read, download, overwrite or delete with.
5. **An anonymous upload is bounded four ways:** a per-file cap (always),
   the link's total and file-count caps (optional), the folder's drive,
   user and tenant quotas, and a rate limit.

## Tenant isolation

| Piece | How it is bound to the tenant |
|---|---|
| `storage.shares`, `storage.share_drops`, `storage.share_drop_uploads`, `storage.tenant_link_policies` | `tenant_id` column defaulting to the task's tenant, row-level security `tenant_isolation`, composite foreign keys (`shares_id_tenant_key`). A token lookup on another tenant's hostname finds no row. |
| Visitor session (`oxi_shares` ring) | The JWT carries `tid`. A ring minted for another tenant is ignored (audit `tenancy.cross_tenant_rejected`, reason `ring_of_other_tenant`). |
| Unlock cookie (password-protected links) | Carries `tid` and a fingerprint of the password hash, so changing or removing the password ends every unlock at once. |
| Link URL | In multi-tenant mode the `url` in API answers is built on the request's hostname, never on a global base URL. |
| Uploaded bytes | A drop writes through the same upload path as a signed-in user, inside the tenant's scope, so the blob lands in the tenant's namespace and counts on its quota. |

A token that is unknown, or belongs to another tenant, or to a tenant
with links switched off, gets the same 404 body. The audit log tells them
apart: `share.access_rejected` with reason `unknown_token`,
`token_of_other_tenant` or `tenant_links_disabled`. The log holds a short
prefix of the token only. The cross-tenant lookup behind
`token_of_other_tenant` runs detached from the request, in platform
scope, after the answer is decided, so it cannot change the response or
its timing.

The token itself is unique across the whole server (one global unique
index), which is what lets that audit lookup name the owning tenant.

## Tenant link policy

`GET` / `PUT /api/admin/tenant/link-policy` (tenant administrator, on the
tenant's own hostnames). Stored in `storage.tenant_link_policies`, one
row per tenant; no row means the default for the server's mode.

| Field | Meaning | Default, multi-tenant | Default, single-tenant |
|---|---|---|---|
| `links_enabled` | Links may be created; existing ones open | `false` | `true` |
| `drops_enabled` | Upload-only links (needs `links_enabled`) | `false` | `true` |
| `require_password` | Every new or changed link must have a password; one cannot be removed | `false` | `false` |
| `max_expiry_days` | A new or changed link must expire within this many days | none | none |

- **Switching links off closes them at once, and keeps them.** Existing
  links answer 404, open visitor sessions stop working (the ring is
  ignored: audit `share.access_rejected`, reason `tenant_links_disabled`,
  door `ring`), creating a link is refused with 405. Switching back on
  reopens the same links.
- **`require_password` and `max_expiry_days` bind new and changed links.**
  Links that already exist are not revoked retroactively; an
  administrator who wants that switches links off, or the owners delete
  them.
- A change is audited (`tenancy.link_policy_set`) and reaches other
  server processes within 15 s (per-tenant cache in `LinkPolicyService`).

## Link controls

| Control | Where | Behaviour |
|---|---|---|
| Expiry | read link: its token grant; drop: `share_drops.expires_at` | 410 after expiry |
| Password | Argon2 hash on the link | never logged; visitor posts it to `POST /api/s/{token}/verify` and gets an unlock cookie; wrong password 401, rate limited |
| Permission | `shares.permission`: `read` or `upload_only` | fixed at creation; a drop must be on a folder |
| Download limit | `max_downloads` (read links) | counted per download; link closes at the limit |
| Revocation | `DELETE /api/shares/{id}` | immediate: the row and its token grant go in one step; the next request with the token or with a session from it fails |

## Drops

`POST /api/shares` with `permission: "upload_only"`, optional
`max_file_bytes`, `max_total_bytes`, `max_files`. The creator needs
write access to the folder, checked in the service like any other write.

The visitor's whole surface:

- `GET /api/s/{token}`: the folder's name, the limits, whether a
  password is needed. No listing, no counters, no ring cookie.
- `POST /api/s/{token}/verify`: password check.
- `POST /api/s/{token}/upload`: one file per request (multipart).
  Answers **201** `{ "received": true, "size": n }` and nothing else: not
  the stored name, not an id.

| Property | How |
|---|---|
| No read of any kind | A drop has no token grant and issues no ring, so every other route sees an anonymous caller. |
| No overwrite, no existence oracle | The file is stored with the "rename on collision" policy; the receipt never says which name it got, so uploading `a.txt` twice looks the same as once. |
| Names | Only the last path segment of the sent name is used, so a name cannot place the file anywhere else. Empty, `.`, `..`, over-long names and control characters are refused (400). |
| Per-file cap | Always set: the link's `max_file_bytes`, else `OXICLOUD_DROP_DEFAULT_MAX_FILE_BYTES` (100 MiB). The stream is cut at the cap: **413**. |
| Total and count caps | One conditional `UPDATE` on `share_drops` reserves the slot and the bytes, so concurrent visitors cannot overrun them; a failed store hands the reservation back. Full: **507**. |
| Quotas | The same drive, user and tenant quota check as a signed-in upload to that folder: **507**. The bytes count against the folder's drive and its owner, as if the owner had uploaded them. |
| Rate limit | `OXICLOUD_RATE_LIMIT_DROP_MAX` uploads per `OXICLOUD_RATE_LIMIT_DROP_WINDOW_SECS` (30 per 60 s) per client address and link: **429**. |
| Provenance | `storage.share_drop_uploads (file_id → share_id, size, time)`. It outlives the link (no foreign key to it) and goes with the file. Audit `share.drop_received`. |
| Refusals | Audit `share.drop_rejected` with the real reason (`expired`, `password_required`, `link_full`, `file_too_large`, `quota_exceeded`, `bad_name`, `folder_gone`, `creator_lost_access`, `creator_inactive`, `not_a_drop`). |

A drop acts with its creator's authority: each upload re-checks that the
creator still has write access to the folder and is an active account. If
not, the drop answers 404 until that is true again.

## Owner departure

Links live on the drive, and a handover moves the drive whole
([Owner Departure](owner-departure.md)), so:

- a **read link** on a handed-over drive keeps working, same token;
- a **drop** on a handed-over drive keeps accepting files, and the new
  owner manages it;
- while the creator is only **deactivated** (custody, nothing moved), a
  read link stays open and a drop is closed until handover or
  reactivation, because a drop acts as its creator.

Pinned in `tests/api/link_controls_and_drops.hurl` § I.

## Known limits

- **A read link's open visitor session survives a password change** until
  the ring expires (8 h). The unlock cookie is revoked at once, so a new
  visitor needs the new password; revoke the link to cut everyone off.
- Policy and grant changes take up to 15 s / 30 s to reach other server
  processes (cache TTLs).
- Two permission levels only: there is no "upload and read" link.
- Still off in multi-tenant mode: ZIP / batch download, search, and
  magic-link invitations.
- No web UI for the tenant policy or for creating drops yet; both are
  API only. The existing share dialog keeps working for read links.

## Tests

| What | Where |
|---|---|
| Every control, the drop surface, caps, quota, rate limit, policy, owner departure (single tenant) | `tests/api/link_controls_and_drops.hurl` |
| Two tenants: token, ring and unlock cookie of one refused on the other; default-off policy; a drop's bytes and rows land in its tenant; audit reasons | `tests/multitenant/50_links_and_drops.hurl` + DB, blob and log checks in `run.sh`; M1 pins in `10_two_tenants.hurl` |
| Row-level security on the four tables with the runtime role | `tests/multi_tenant_db_isolation.rs` step 10 |
| Reservation: each cap, release, expiry, 20 concurrent visitors for 3 slots, provenance | `share_drop_pg_repository.rs` (`--features integration_tests`) |
| Allowlist: only the three visitor operations under `/api/s` | unit tests in `middleware/tenant.rs` |
