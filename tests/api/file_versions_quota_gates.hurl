# =============================================================
# OxiCloud — the drive and user quota gates count current content:
# version history never makes a write refusable
# =============================================================
# Regression (M2 phase B review, 2026-12-06): phase A's rule is "a save
# is never refused because of version history alone" (project owner,
# docs/architecture/file-versions.md § Quota), but it held only AFTER a
# save, in `storage.file_versions_settle`. Every pre-write gate (the
# user envelope and the drive cap) still compared counters that include
# history with the quota, so a write that fit beside the current content
# was refused with 507 while old versions filled the quota. The tenant
# gate already counted current content only. Each door below has its own
# pre-check and returned 507 before the fix; the pin is that each now
# succeeds AND that history gives way after it, oldest first.
#
# Layer: the gates' SQL is pinned by `version_room_integration_tests`
# (storage_usage_service.rs); this file pins the wire, one door each,
# because every door calls the gates itself and a door that kept its
# own counter check would slip through the SQL tests.
#
# Arithmetic (every content 42 bytes unless noted; envelope 400):
#   setup: one file + 8 saves      → files 42 + history 8×42 = 378
#   free by the counter: 22 bytes — every 42-byte write below is over it
#   free beside current content: 400 − 42 = 358
#   each door adds 42 → 420 > 400 → the oldest version (42) goes → 378
# so the counter stays 378 and the history shrinks by one per door.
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
{ "username": "fvg-ann", "password": "FvgAnnPassword1!", "email": "fvg-ann@example.com", "role": "user" }

HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"


PUT {{base_url}}/api/admin/users/{{ann_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 400 }

HTTP 200


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "fvg-ann", "password": "FvgAnnPassword1!" }

HTTP 200
[Captures]
ann_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{ "label": "file_versions_quota_gates" }

HTTP 200
[Captures]
nc_user: jsonpath "$.username"
nc_pass: jsonpath "$.password"


GET {{base_url}}/api/folders
Authorization: Bearer {{ann_token}}

HTTP 200
[Captures]
home: jsonpath "$[0].id"


# ─────────────────────────────────────────────────────────────
# Setup — one file and eight saves: 42 bytes of content, 336 of
# history. Same-size saves pass every gate (growth 0).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{home}}
file: file,fixtures/version-v1.txt; text/plain

HTTP 201
[Captures]
f_id: jsonpath "$.id"


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v1.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v1.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


# Newest first: the last save kept v2, the one before it v1, then v3.
GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Captures]
v3_hash: jsonpath "$[2].content_hash"
[Asserts]
jsonpath "$" count == 8
jsonpath "$[0].content_hash" == "84d3a666f73a723880fb80ad64cac09d38234fb717bd24ceb332674a07784023"


# The upload's usage delta lands on a background task.
GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# ─────────────────────────────────────────────────────────────
# Door 1 — REST multipart upload (`POST /api/files/upload`):
# `check_storage_quota` + `check_drive_quota_by_folder`.
# Before the fix: 378 + 42 > 400 → 507.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{home}}
file: file,fixtures/quota-gates-new.txt; text/plain

HTTP 201


# History gives way once the write has landed: the oldest version goes.
GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 7


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# ─────────────────────────────────────────────────────────────
# Door 2 — REST content replace (`PUT /api/files/{id}/content`),
# growing 42 → 84 bytes: the gate checks the growth (42).
# Before the fix: 378 + 42 > 400 → 507. The save also keeps the
# replaced content as a version, so two old versions go for one new.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/files/{{f_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/quota-gates-grown.txt; text/plain

HTTP 200


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 6
jsonpath "$[0].content_hash" == "{{v3_hash}}"


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# ─────────────────────────────────────────────────────────────
# Door 3 — REST chunked upload (`POST /api/uploads`): the gate runs
# when the session is created, on the declared `total_size`.
# Before the fix: 507 at session creation.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/uploads
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{
  "filename": "fvg-chunked.txt",
  "folder_id": "{{home}}",
  "content_type": "text/plain",
  "total_size": 42,
  "chunk_size": 1048576
}

HTTP 201
[Captures]
upload_id: jsonpath "$.upload_id"


PATCH {{base_url}}/api/uploads/{{upload_id}}?chunk_index=0
Authorization: Bearer {{ann_token}}
Content-Type: application/octet-stream
`quota gates: REST chunked door, 42 bytes!!`

HTTP 200


POST {{base_url}}/api/uploads/{{upload_id}}/complete
Authorization: Bearer {{ann_token}}

HTTP 201
[Asserts]
jsonpath "$.size" == 42


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 5


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# ─────────────────────────────────────────────────────────────
# Door 4 — WebDAV PUT (`/webdav/…`): `check_storage_quota` on the
# ingested size. Before the fix: 507.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/webdav/fvg-dav.txt
Authorization: Bearer {{ann_token}}
Content-Type: text/plain
`quota gates: WebDAV PUT door, 42 bytes!!!!`

HTTP 201


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 4


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# ─────────────────────────────────────────────────────────────
# Door 5 — Nextcloud WebDAV PUT (`/remote.php/dav/files/…`): its own
# `check_storage_quota` on the ingested size. Before the fix: 507.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/remote.php/dav/files/{{nc_user}}/fvg-nc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_user}}: {{nc_pass}}
`quota gates: NC WebDAV PUT door, 42 bytes!`

HTTP 201


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 3


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# ─────────────────────────────────────────────────────────────
# Door 6 — Nextcloud chunked upload: the fused
# `check_upload_quotas` runs on every chunk PUT, then the assembly
# (MOVE) passes the upload service's own gates. Before the fix: 507
# on the chunk.
# ─────────────────────────────────────────────────────────────
MKCOL {{base_url}}/remote.php/dav/uploads/{{nc_user}}/fvg-session
[BasicAuth]
{{nc_user}}: {{nc_pass}}

HTTP 201


PUT {{base_url}}/remote.php/dav/uploads/{{nc_user}}/fvg-session/00001
[BasicAuth]
{{nc_user}}: {{nc_pass}}
`quota gates: NC chunked door, 42 bytes!!!!`

HTTP 201


MOVE {{base_url}}/remote.php/dav/uploads/{{nc_user}}/fvg-session/.file
Destination: {{base_url}}/remote.php/dav/files/{{nc_user}}/fvg-nc-chunked.txt
[BasicAuth]
{{nc_user}}: {{nc_pass}}

HTTP 201


# Two versions left, the newest two (oldest first gave way each time),
# and the counter back at 378: files 294 + history 84.
GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$[0].content_hash" == "{{v3_hash}}"
jsonpath "$[1].content_hash" == "84d3a666f73a723880fb80ad64cac09d38234fb717bd24ceb332674a07784023"


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# Pruning never touches current content.
GET {{base_url}}/api/files/{{f_id}}
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
body == "quota-gates fixture: grown, line 1.......\nquota-gates fixture: grown, line 2.......\n"


GET {{base_url}}/webdav/fvg-dav.txt
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
body == "quota gates: WebDAV PUT door, 42 bytes!!!!"


# ─────────────────────────────────────────────────────────────
# Current content alone does not fit: still 507, and the refusal
# costs no history. Files 294 + 135 > 400, whatever history holds.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{home}}
file: file,fixtures/refcount-cascade-small.txt; text/plain

HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2


# ─────────────────────────────────────────────────────────────
# The drive cap: a shared drive of 150 bytes, owned by ann. History
# there gives way the same way, and it is the drive's history, not
# ann's: a shared drive is in no one's envelope, so her versions stay.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{
  "kind": "shared",
  "name": "fvg-capped",
  "owner": { "type": "user", "id": "{{ann_id}}" },
  "quota_bytes": 150
}

HTTP 201
[Captures]
cap_drive: jsonpath "$.id"
cap_root: jsonpath "$.root_folder_id"


# Also a write the uploader's envelope counter alone would refuse
# (378 + 42 > 400): admitted, and it prunes none of her history, since
# its bytes land in the shared drive.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{cap_root}}
file: file,fixtures/version-v1.txt; text/plain

HTTP 201
[Captures]
s_id: jsonpath "$.id"


PUT {{base_url}}/api/files/{{s_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{s_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


GET {{base_url}}/api/drives
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$[?(@.id=='{{cap_drive}}')].used_bytes" == 126


# 126 + 42 > 150, but current content 42 + 42 fits. Before the fix:
# 507 from `check_drive_quota_by_folder`.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{cap_root}}
file: file,fixtures/quota-gates-new.txt; text/plain

HTTP 201


# The drive's oldest version (v1) gave way; v2 stays.
GET {{base_url}}/api/files/{{s_id}}/versions
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "84d3a666f73a723880fb80ad64cac09d38234fb717bd24ceb332674a07784023"


GET {{base_url}}/api/drives
Authorization: Bearer {{ann_token}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$[?(@.id=='{{cap_drive}}')].used_bytes" == 126


# Her own history and envelope are as they were.
GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 378


# Current content alone over the cap (84 + 84 > 150; her envelope
# would take it): refused by the drive, and its history stays.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{cap_root}}
file: file,fixtures/quota-gates-grown.txt; text/plain

HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


GET {{base_url}}/api/files/{{s_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1


# Cleanup: her drives go to the admin (owner departure).
DELETE {{base_url}}/api/admin/users/{{ann_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
