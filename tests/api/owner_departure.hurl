# =============================================================
# OxiCloud — owner departure: custody on deactivation, handover
# on "transfer now" and on delete, and the refusals that change
# nothing
# =============================================================
# docs/architecture/owner-departure.md. Decision (project owner,
# M2 phase B): deleting a user deletes no files; deactivation moves
# nothing but gives a successor owner access at once; delete or
# "transfer now" hands the personal drive over WHOLE (same ids) as an
# extra drive of the successor, "<user>'s files", with its bytes; a
# successor whose quota cannot hold them is refused and nothing
# changes. On delete, a personal drive with nothing at all in it is
# removed instead of handed over (confirmed by the project owner,
# 2026-12-06). Single-tenant here;
# tests/multitenant/40_* covers the tenant boundary.
#
# Cast: dana departs (deactivate → reactivate → deactivate → transfer
# now), eve is deleted, sam is the successor, tiny has a 10-byte quota,
# ivy is deactivated, ext is an external user, tom keeps one file, in
# the trash. Both fixtures are 32 bytes (hello.txt, hello-copy.txt).
#
# Denials are 404 on the file routes (anti-enumeration), so "sam cannot
# read dana's file" is a 404.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-dana", "password": "OdDanaPassword1!", "email": "od-dana@example.com", "role": "user" }

HTTP 201
[Captures]
dana_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-sam", "password": "OdSamPassword1!", "email": "od-sam@example.com", "role": "user" }

HTTP 201
[Captures]
sam_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-tiny", "password": "OdTinyPassword1!", "email": "od-tiny@example.com", "role": "user" }

HTTP 201
[Captures]
tiny_id: jsonpath "$.user.id"


PUT {{base_url}}/api/admin/users/{{tiny_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 10 }

HTTP 200


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-ivy", "password": "OdIvyPassword1!", "email": "od-ivy@example.com", "role": "user" }

HTTP 201
[Captures]
ivy_id: jsonpath "$.user.id"


PUT {{base_url}}/api/admin/users/{{ivy_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false }

HTTP 200


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-ext", "password": "OdExtPassword1!", "email": "od-ext@example.com", "role": "user", "is_external": true }

HTTP 201
[Captures]
ext_id: jsonpath "$.user.id"


# ── dana stores a file ───────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-dana", "password": "OdDanaPassword1!" }

HTTP 200
[Captures]
dana_token: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{dana_token}}

HTTP 200
[Captures]
dana_home: jsonpath "$[0].id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{dana_token}}
[MultipartFormData]
folder_id: {{dana_home}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
dana_file: jsonpath "$.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-sam", "password": "OdSamPassword1!" }

HTTP 200
[Captures]
sam_token: jsonpath "$.access_token"


# Control: before any departure sam cannot read dana's file.
GET {{base_url}}/api/files/{{dana_file}}
Authorization: Bearer {{sam_token}}

HTTP 404


# ── refusals while dana is active: each leaves her as she was ──
# A successor is named only when deactivating.
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": true, "successor_id": "{{sam_id}}" }

HTTP 400


# Not herself.
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{dana_id}}" }

HTTP 400


# Not a deactivated user.
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{ivy_id}}" }

HTTP 400


# Not an external user.
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{ext_id}}" }

HTTP 400


# Not someone who does not exist.
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "00000000-0000-4000-8000-0000000000aa" }

HTTP 400


# "Transfer now" takes no drive from under an active user.
POST {{base_url}}/api/admin/users/{{dana_id}}/handover
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "successor_id": "{{sam_id}}" }

HTTP 409


# None of that deactivated her.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-dana", "password": "OdDanaPassword1!" }

HTTP 200


# ── deactivation: custody, nothing moves ──────────────────────
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{sam_id}}" }

HTTP 200


GET {{base_url}}/api/files/{{dana_file}}
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
body == "Hello from OxiCloud Hurl tests.\n"


# Custody is access to the files, not a drive: sam's list is his own.
GET {{base_url}}/api/drives
Authorization: Bearer {{sam_token}}

HTTP 200
[Captures]
sam_drive: jsonpath "$[0].id"
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].default_for_user" == "{{sam_id}}"


# ── reactivation takes custody back ───────────────────────────
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": true }

HTTP 200


GET {{base_url}}/api/files/{{dana_file}}
Authorization: Bearer {{sam_token}}

HTTP 404


# ── deactivate again, then "transfer now" ─────────────────────
PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{sam_id}}" }

HTTP 200


# tiny has 10 bytes; the drive holds 32. Refused, nothing changes.
POST {{base_url}}/api/admin/users/{{dana_id}}/handover
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "successor_id": "{{tiny_id}}" }

HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


# sam's custody survived the refused handover.
GET {{base_url}}/api/files/{{dana_file}}
Authorization: Bearer {{sam_token}}

HTTP 200


POST {{base_url}}/api/admin/users/{{dana_id}}/handover
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "successor_id": "{{sam_id}}" }

HTTP 200
[Asserts]
jsonpath "$.user_id" == "{{dana_id}}"
jsonpath "$.successor_id" == "{{sam_id}}"
jsonpath "$.drives" count == 1
jsonpath "$.drives[0].name" == "od-dana's files"
jsonpath "$.drives[0].previous_name" == "Personal"
jsonpath "$.drives[0].bytes" == 32
jsonpath "$.bytes" == 32
jsonpath "$.shared_drive_ids" count == 0
[Captures]
dana_drive: jsonpath "$.drives[0].drive_id"


# The drive is sam's now, under its new name, with the same file id.
GET {{base_url}}/api/drives
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$[*].id" contains "{{dana_drive}}"
jsonpath "$[*].name" contains "od-dana's files"


# Regression pin: the successor's home stays the first root. The root
# listing was in name order only, and "od-dana's files" sorts before
# "Personal" in the test database's collation, so `$[0]`, which clients
# and most of this suite take as the home, became the handed-over drive.
# The full API run caught it: the suite's admin receives the drive of
# every user an earlier file deletes, and ten files then wrote into the
# wrong drive. Fixed by `HOME_ROOT_FIRST` in folder_db_repository.rs.
GET {{base_url}}/api/folders
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$[0].drive_id" == "{{sam_drive}}"
jsonpath "$[1].drive_id" == "{{dana_drive}}"
jsonpath "$[1].name" == "od-dana's files"


GET {{base_url}}/api/files/{{dana_file}}
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
body == "Hello from OxiCloud Hurl tests.\n"


# The bytes moved to sam's quota.
GET {{base_url}}/api/auth/me
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 32


# Nothing left to hand over.
POST {{base_url}}/api/admin/users/{{dana_id}}/handover
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{}

HTTP 409


# ── delete: eve's drive survives as sam's ─────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-eve", "password": "OdEvePassword1!", "email": "od-eve@example.com", "role": "user" }

HTTP 201
[Captures]
eve_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-eve", "password": "OdEvePassword1!" }

HTTP 200
[Captures]
eve_token: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{eve_token}}

HTTP 200
[Captures]
eve_home: jsonpath "$[0].id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{eve_token}}
[MultipartFormData]
folder_id: {{eve_home}}
file: file,fixtures/hello-copy.txt; text/plain

HTTP 201
[Captures]
eve_file: jsonpath "$.id"


# The upload's usage delta lands on a background task; wait for it so
# the drive counts the 32 bytes the quota check below reads.
DELETE {{base_url}}/api/admin/users/{{eve_id}}?successor_id={{tiny_id}}
Authorization: Bearer {{admin_token}}
[Options]
delay: 300ms

HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


DELETE {{base_url}}/api/admin/users/{{eve_id}}?successor_id={{eve_id}}
Authorization: Bearer {{admin_token}}

HTTP 400


# The query is closed: a misspelt successor is not silently ignored
# (which would hand the files to the caller instead).
DELETE {{base_url}}/api/admin/users/{{eve_id}}?successor={{sam_id}}
Authorization: Bearer {{admin_token}}

HTTP 400


# eve is still there after every refusal.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-eve", "password": "OdEvePassword1!" }

HTTP 200


DELETE {{base_url}}/api/admin/users/{{eve_id}}?successor_id={{sam_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


# Gone: the same refusal as any unknown username.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-eve", "password": "OdEvePassword1!" }

HTTP 403


GET {{base_url}}/api/files/{{eve_file}}
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
body == "Hello from OxiCloud Hurl tests.\n"


GET {{base_url}}/api/drives
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 3
jsonpath "$[*].name" contains "od-eve's files"


GET {{base_url}}/api/auth/me
Authorization: Bearer {{sam_token}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 64


# ── the successor departs in turn: the drives he took over move on ──
# Regression pin: a handed-over drive is nobody's default, so a delete
# that looked only at the default drive left it ownerless. The quota
# check counts every drive (64 bytes > tiny's 10) ...
DELETE {{base_url}}/api/admin/users/{{sam_id}}?successor_id={{tiny_id}}
Authorization: Bearer {{admin_token}}

HTTP 507


PUT {{base_url}}/api/admin/users/{{tiny_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 0 }

HTTP 200


# ... and with room, the drives he took over go to tiny under their own
# names.
DELETE {{base_url}}/api/admin/users/{{sam_id}}?successor_id={{tiny_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-tiny", "password": "OdTinyPassword1!" }

HTTP 200
[Captures]
tiny_token: jsonpath "$.access_token"


# sam never stored anything, so his own drive is not among them: an
# empty drive is removed at delete, not handed over (confirmed by the
# project owner, 2026-12-06).
# Before, tiny got an empty "od-sam's files" too, and the suite's admin
# ended a full run with 111 of them. tiny: her own, dana's, eve's.
GET {{base_url}}/api/drives
Authorization: Bearer {{tiny_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 3
jsonpath "$[*].name" not contains "od-sam's files"
jsonpath "$[*].name" contains "od-dana's files"
jsonpath "$[*].name" contains "od-eve's files"


# Removed, not left ownerless somewhere: no drive with that id exists.
GET {{base_url}}/api/admin/drives
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$[*].id" not contains "{{sam_drive}}"
jsonpath "$[*].id" contains "{{dana_drive}}"


GET {{base_url}}/api/files/{{dana_file}}
Authorization: Bearer {{tiny_token}}

HTTP 200


GET {{base_url}}/api/files/{{eve_file}}
Authorization: Bearer {{tiny_token}}

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{tiny_token}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 64


# ── a drive holding only a trashed file is not empty ──────────
# The trash is content: tom's drive goes to tiny whole, his file still
# in the trash. The rule a user's own drive delete uses ignores the
# trash (`DriveRepository::is_empty`); reusing it here would delete
# trashed files with the drive.
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "od-tom", "password": "OdTomPassword1!", "email": "od-tom@example.com", "role": "user" }

HTTP 201
[Captures]
tom_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "od-tom", "password": "OdTomPassword1!" }

HTTP 200
[Captures]
tom_token: jsonpath "$.access_token"


GET {{base_url}}/api/drives
Authorization: Bearer {{tom_token}}

HTTP 200
[Captures]
tom_drive: jsonpath "$[0].id"


GET {{base_url}}/api/folders
Authorization: Bearer {{tom_token}}

HTTP 200
[Captures]
tom_home: jsonpath "$[0].id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{tom_token}}
[MultipartFormData]
folder_id: {{tom_home}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
tom_file: jsonpath "$.id"


DELETE {{base_url}}/api/files/{{tom_file}}
Authorization: Bearer {{tom_token}}

HTTP 204


DELETE {{base_url}}/api/admin/users/{{tom_id}}?successor_id={{tiny_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


GET {{base_url}}/api/drives
Authorization: Bearer {{tiny_token}}

HTTP 200
[Asserts]
jsonpath "$[*].id" contains "{{tom_drive}}"
jsonpath "$[*].name" contains "od-tom's files"


GET {{base_url}}/api/trash/resources
Authorization: Bearer {{tiny_token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].drive_id" contains "{{tom_drive}}"


# ── cleanup ──────────────────────────────────────────────────
# Every delete hands over to the admin calling (the default): the
# fixtures' files end up in the admin's drive list, never deleted.
# Drives with nothing in them (ivy's, tiny's own) are removed.
DELETE {{base_url}}/api/admin/users/{{dana_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{ivy_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{ext_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{tiny_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
