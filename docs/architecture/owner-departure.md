# Owner Departure

> Status: **M2 phase B** of the multi-tenant fork. Applies to single-tenant
> installs too; the code is in its own files (`owner_departure_*`), with
> two hooks into `AuthApplicationService`.
> Plan: [`../plan/multi-tenant-m2.md`](../plan/multi-tenant-m2.md).

What happens to a user's files when an admin deactivates or deletes them.
The rule, approved by the project owner (Coleman) as one package:

1. **Deleting a user deletes no files.** The admin may name a successor;
   the default is the admin doing the delete.
2. **Deactivation moves nothing.** The successor gets owner-level access
   to the user's personal files at once, and becomes an owner of every
   shared drive the user leaves with no active owner. Reactivation puts
   everything back as it was.
3. **On delete, or an admin "transfer now"**, the personal drive stays
   whole and becomes an extra drive of the successor, named
   "<user>'s files". Ids, links, grants, trash and version history are
   kept; nothing is copied. Its bytes move from the departed user's quota
   to the successor's.
4. **If the successor's quota cannot hold the bytes, the handover is
   refused and nothing changes.**
5. Single-tenant installs get the same behaviour.

One addition, **confirmed by Coleman 2026-12-06**: on delete, a personal
drive that is completely empty is
removed instead of handed over ([below](#empty-drives-are-removed-at-delete)).
A drive with anything at all in it is still handed over whole.

Calendars, contacts, playlists, external mounts, face data, sessions and
app passwords still go with the user on delete, as before.

| Admin action | Personal drives | Shared drives with no other active owner | Undone by |
|---|---|---|---|
| Deactivate (`PUT /api/admin/users/{id}/active`, `active: false`) | Successor gets an owner grant on each root folder (custody) | Successor gets an owner grant on the drive (custody) | Reactivation |
| Reactivate (`active: true`) | Custody taken back | Custody taken back | — |
| Transfer now (`POST /api/admin/users/{id}/handover`, user must be deactivated) | Handed over: extra drives of the successor | Custody stays until reactivation or delete | Nothing (final) |
| Delete (`DELETE /api/admin/users/{id}`) | Handed over; a completely empty one is removed | Successor becomes an owner for good | Nothing (final) |

## The successor

`successor_id` on all three requests; when it is left out, the admin
calling. It must be an **active, internal user of the same tenant**, other
than the user departing. Row-level security hides every other tenant's
users, so a user of another tenant is refused exactly like an unknown id
(400, `successor_not_found`). External users have no storage and cannot
own drives (`successor_external`); a deactivated user could not use the
files (`successor_inactive`). A successor named while *re*activating is
an error, not ignored.

The existing admin gates run first and are unchanged: no acting on
yourself, and only on users you outrank (`require_can_modify`).

## Deactivation: custody

Nothing moves. `OwnerDepartureService::set_active` gives the successor:

- an **owner grant on the root folder** of each of the user's personal
  drives — not on the drive. Personal drives have exactly one owner, and
  their bytes are charged to that owner's envelope
  (`file_versions_settle` reads the drive's one user owner). A second
  drive owner would split the accounting; a folder grant gives the same
  access (owner cascades to everything below) and charges nobody;
- an **owner grant on every shared drive** the user owns with no other
  active owner — no active user holding the owner role on it, directly or
  through any group (the group walk goes down from the granted group, so
  it never visits every user of the tenant).

Each grant this creates, or upgrades from a lesser role, is recorded in
`storage.owner_departure_grants` with the role and expiry it had before.
**Reactivation takes back exactly those**: a created grant is deleted, an
upgraded one gets its old role and expiry back. A grant someone changed
in the meantime (revoked, re-scoped, given an expiry) no longer matches
the record and is left as they left it.

Custody passes on. When a custodian is deactivated or deleted, the
custody they hold for other departed users goes to their own successor,
still recorded against the user it belongs to, so that user's
reactivation still takes it back.

The record table is tenant-scoped like every other (RLS
`tenant_isolation`, composite foreign keys to `auth.users (id,
tenant_id)`, cascading when either user is deleted).

## Delete and "transfer now": handover

`OwnerDepartureService::hand_over_on_delete` runs **inside the delete
transaction, before the user row goes**; `transfer_now` runs the same
handover in its own transaction for a deactivated user who stays. Each
of the user's personal drives — the default one, plus any handed to them
earlier when someone else departed — is moved:

1. `storage.drives.default_for_user` is set to NULL. That is what takes
   the drive out of the `ON DELETE CASCADE` from the user row: the
   cascade would otherwise delete the drive and everything in it.
2. The departed user's owner grant on the drive is replaced by the
   successor's. Every other grant, on the drive or on anything in it,
   stays.
3. The drive's `used_bytes` (files, trash and versions) move from the
   departed user's envelope to the successor's. The tenant total does
   not change.
4. The root folder is **renamed in place** (below).
5. Public links into the drive are re-owned by the successor, who can
   then list and revoke them. A link never depended on its creator, so it
   keeps working throughout.

Shared drives the user alone owned get the successor as an owner for
good (delete only), and custody the user held passes on (delete only).
Custody given at deactivation on the personal root folders is released:
owning the drive supersedes it.

Nothing is copied: files, folders, trash, versions and grants keep their
ids and rows. A drive handed over a second time (its new owner departs
in turn) moves on with the rest under its existing name.

### Empty drives are removed at delete

> **Confirmed by Coleman 2026-12-06**, as an addition to the approved
> rule. It is one branch in `OwnerDepartureService::hand_over` and one
> port method (`remove_if_empty`).

Handing every drive over meant a user who never stored anything left
the successor an empty "<user>'s files"; the API suite's admin ended a
run holding 111 of them. So on **delete**, each personal drive that is
**completely empty** is removed instead of handed over. Empty means:

- no files, trashed or not, in a folder or not;
- no folders besides the root, trashed or not;
- so nothing in trash and no versions either: trash is a flag on those
  rows, and a version belongs to a file row (composite foreign key,
  cascading);
- no grant on the drive or its root for anyone but the departing user,
  and no public link to the root. A colleague given the folder, or an
  upload link that collects files into it, keeps working: the drive is
  handed over. Custody from a deactivation does not count; it is
  released first.

A drive with anything at all is handed over whole, as above. The quota
check counts the handed-over drives only. "Transfer now" removes
nothing: the user stays, so every drive is handed over as before.

**Nothing can land in between.** The test and the removal are one
`DELETE … WHERE NOT EXISTS (…)` statement, on a drive row the departure
already holds `FOR UPDATE` (locked by an earlier statement of the same
transaction, `lock_personal_drives`). Creating or moving a file or
folder into the drive takes `FOR KEY SHARE` on that row through the
`drive_id` foreign key, so:

- a write that started first holds the row until it commits; the lock
  waits for it, and the delete statement, a later statement with its
  own snapshot (READ COMMITTED), sees what it wrote and leaves the
  drive alone;
- a write that starts after waits for the departure to commit, then
  fails on the missing drive.

Testing in the statement that takes the lock would not do: it would test
against a snapshot from before the waiting write, and the drive's
`ON DELETE CASCADE` would then delete what that write created. The
statement itself deletes no file: when the drive is not empty, it
deletes nothing. A grant or link created on the root meanwhile goes
with the root folder (`trg_cleanup_role_grants_folder`, then
`cleanup_share_on_last_role_grant_delete`), so no link is left pointing
at nothing.

The removal is the drive-delete path's (`DrivePgRepository::delete_atomic`)
inside the departure's transaction: the drive row, its grants, the root
folder. Audit: `user.empty_drives_removed`, with the drive ids and root
names. The cost is a few index probes per drive at delete.

### The root rename: in place, ids kept

The drive's display name is its root folder's name, so naming the drive
"<user>'s files" means renaming that folder. **Chosen: `UPDATE
storage.folders SET name` on the root.** It loses nothing and changes no
id: the folder triggers (`trg_folders_path`, `trg_folders_cascade_path`)
re-derive the text `path` of the subtree; every file and folder id, every
grant, link and version row is untouched. The previous name is kept in
the `user.files_handed_over` audit line and in the handover response
(`previous_name`). The cost is one path rewrite over the subtree, inside
the admin's transaction — proportional to the drive, paid once.

Rejected:

- **Leave the root as it is ("Personal").** The successor would hold
  several drives called "Personal" with nothing to tell them apart, and
  drives have no name column of their own to put the label in.
- **Create a new root and move the contents under it.** Changes the
  root's id, which breaks grants and links on the root itself and every
  client that cached it.

The name is the user's full name, else username, else e-mail
(`User::display_full`); `/` and `\` become `-`, the label is capped at 200
characters, and a clash with a drive the successor already has
(case-insensitive) gets " (2)", " (3)", …. A drive handed over a second
time keeps its name unless it clashes.

### The successor's home stays first

A handed-over root is one more root folder in the successor's
`GET /api/folders`. That list was in name order only, and "<user>'s
files" usually sorts before "Personal", so its first entry, which
clients take as the home, could become a handed-over drive. The listing
now puts the root of the caller's default drive first, then the rest by
name (`HOME_ROOT_FIRST` in `folder_db_repository.rs`, both the plain and
the paginated listing). `GET /api/drives` already listed the default
drive first.

An admin who deletes users without naming a successor collects one extra
drive per user who stored anything; empty drives are removed at delete
(above). The successor can delete a handed-over drive once it is empty
(see Limits).

### Quota

The successor's envelope must hold every byte of every drive handed over
— history included: the drive moves whole, and pruning someone's
versions to make a handover fit would lose them. If it cannot (`quota >
0` and `needed > quota - used`), the handover is refused with **507**
(`QuotaExceeded`) and audit `user.handover_rejected`, reason
`successor_quota`; the transaction rolls back and nothing has changed —
the user is still there (delete) or still holds the drive (transfer).
Choose another successor or raise their quota first. A tenant quota is
unaffected: the bytes stay in the tenant.

## Locking

Drive rows first (`FOR UPDATE OF d`), then the successor's user row —
the order every usage write takes (drive, then user, then the tenant
counters). A concurrent upload into the departing drive therefore waits
for the handover, then charges the drive's new owner. If PostgreSQL ever
detects a deadlock it aborts one side: if that is the departure, the
whole transaction rolls back and the admin retries; if it is a usage
counter update, that is a bounded drift the `usage_reconcile` job
corrects (counters are a cache, never the record of what is stored).

## API

| Request | Body / query | Success | Refusals |
|---|---|---|---|
| `PUT /api/admin/users/{id}/active` | `{"active": false, "successor_id": "…"}` (successor optional) | 200 | 400 bad successor, or a successor with `active: true` |
| `DELETE /api/admin/users/{id}` | `?successor_id=…` (optional; unknown query keys are refused) | 200 | 400 bad successor, 507 successor quota |
| `POST /api/admin/users/{id}/handover` | `{"successor_id": "…"}` or `{}` | 200 `HandoverDto` | 400 bad successor, 409 user still active or nothing left to hand over, 507 successor quota |

`HandoverDto`: `user_id`, `successor_id`, `drives[]` (`drive_id`,
`name`, `previous_name`, `bytes`; the user's own drive first), `bytes`
(total), `shared_drive_ids`.

These sit under `/api/admin/users`, so in multi-tenant mode a tenant's
own administrators reach them on the tenant's hostnames
(`middleware/tenant.rs`).

## Audit

| Event | When | Reasons |
|---|---|---|
| `user.custody_granted` | A deactivation gave custody | — |
| `user.custody_released` | A reactivation took it back | — |
| `user.files_handed_over` | A delete or transfer handed drives over (ids, names before and after, bytes) | — |
| `user.empty_drives_removed` | A delete removed completely empty personal drives instead (ids, root names) | — |
| `user.handover_rejected` | Any refusal | `successor_not_found`, `successor_is_departing_user`, `successor_inactive`, `successor_external`, `successor_quota`, `user_active`, `no_personal_drive`, `self_target` |

## Limits and follow-ups

- **Transfer now leaves shared-drive custody alone**; it moves the
  personal drives only. Custody on shared drives ends at reactivation, or
  becomes ownership at delete.
- **A handed-over drive is a personal drive**: single owner, no
  membership API. The successor can share what is in it, and can delete
  the drive only once it is empty (the drive-delete rule for any drive
  that is nobody's default).
- No web UI yet: the successor is chosen through the API.
- **Folderless files travel unseen.** `PUT /api/files/{id}/move` still
  accepts `folder_id: null`, though no listing returns such a file
  (`GET /api/files` requires a folder). One moved there stays in the
  handed-over drive, reachable by id only, and blocks deleting the drive
  (the drive-delete guard counts it). Before owner departure the user
  delete cascaded it away. Either refuse the null move or list such
  files; not decided here. Such a file also keeps its drive from being
  removed as empty at delete: the drive is handed over.

The open items are tracked in the M2 plan's follow-ups
([`../plan/multi-tenant-m2.md`](../plan/multi-tenant-m2.md#follow-ups)).

## Tests

| What | Where |
|---|---|
| Custody given and taken back exactly (upgraded grant restored with its expiry); a grant changed meanwhile left alone; the drive survives the user row's cascade with ids, renamed root, re-derived paths, re-owned links and moved bytes; sole-owned shared drives; quota refusal changes nothing; transfer needs a deactivated user; custody passes on; a handed-over drive moves on when its new owner departs | `owner_departure_pg_repository.rs` (`--features integration_tests`) |
| Empty drives: an empty drive (own and handed-over, custody on it) is removed with its root and grants; a drive holding only a trashed file, only version history, or reachable by a colleague's grant or a link is handed over; a folder created just before the delete keeps the drive; a folder created while the removal is open fails | same file, the `Empty drives` tests. Red-checked: with the trash ignored, without the earlier lock, or with grants and links ignored, the matching test fails |
| Successor rules, quota rule, drive naming | unit tests in `owner_departure_service.rs`, `owner_departure_ports.rs` |
| REST end to end, single tenant: every refusal leaves the user as they were, custody and reactivation, transfer now, delete, the second departure, an empty drive removed and not handed over, a drive holding only a trashed file handed over, the successor's home still first in `GET /api/folders` | `tests/api/owner_departure.hurl` |
| Across tenants: a successor from another tenant is refused, another tenant's admin cannot act on the user, records and drives stay in the tenant | `tests/multitenant/40_tenant_quota_and_departure.hurl` + checks in `tests/multitenant/run.sh` |
