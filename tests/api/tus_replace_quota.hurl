# =============================================================
# OxiCloud — replacing a file over tus when the quota is nearly full
# =============================================================
# Multi-tenant fork, M2 phase D (2026-12-07, "match OpenCloud, large
# video files"). The tus door's default for a taken name is now
# `replace`: the upload becomes new content of the file and the old
# content becomes a version. For a large video that is the case that
# matters for quota: the file is 12 GiB, the quota 20 GiB, and the new
# cut is uploaded under the same name.
#
# The rule (docs/architecture/file-versions.md § Quota): a save is never
# refused because of version history. The gate asks whether the new
# CURRENT content fits; old versions give way afterwards, oldest first.
# What this file pins for the tus door:
#   - a replace is admitted when only the growth fits (the door must ask
#     for the growth over the current content, not the whole length);
#   - the old content is kept as a version while it fits;
#   - when it no longer fits, the oldest version goes, not the save;
#   - a file whose current content does not fit is still 507, at
#     creation, before a byte is sent.
#
# Arithmetic: quota 50 bytes, every content 20 bytes.
#   upload               files 20, history  0 → 20
#   replace 1            files 20, history 20 → 40   (kept)
#   replace 2            files 20, history 40 → 60 > 50 → oldest goes → 40
#   another 40-byte file files 20 + 40 = 60 > 50 → 507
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
{ "username": "tq-ann", "password": "TqAnnPassword1!", "email": "tq-ann@example.com", "role": "user" }

HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"


PUT {{base_url}}/api/admin/users/{{ann_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 50 }

HTTP 200


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "tq-ann", "password": "TqAnnPassword1!" }

HTTP 200
[Captures]
ann: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{ann}}

HTTP 200
[Captures]
home_b64: jsonpath "$[0].id" utf8Encode base64Encode


# The file: 20 bytes.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{ann}}
Tus-Resumable: 1.0.0
Upload-Length: 20
Upload-Metadata: filename dHEtdmlkZW8ubXA0,folder_id {{home_b64}}
Content-Type: application/offset+octet-stream
`tq-content-one-aaaa!`

HTTP 201
[Captures]
f_id: header "X-OxiCloud-File-Id"
one_hash: header "X-OxiCloud-Content-Hash"
[Asserts]
header "X-OxiCloud-Save-Kind" == "created"


# Replace 1, same name, no on_conflict (the default). By the counter
# 20 + 20 fits anyway; the old content is kept as a version.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{ann}}
Tus-Resumable: 1.0.0
Upload-Length: 20
Upload-Metadata: filename dHEtdmlkZW8ubXA0,folder_id {{home_b64}}
Content-Type: application/offset+octet-stream
`tq-content-two-bbbb!`

HTTP 201
[Captures]
two_hash: header "X-OxiCloud-Content-Hash"
[Asserts]
header "X-OxiCloud-Save-Kind" == "updated"
header "X-OxiCloud-File-Id" == "{{f_id}}"


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "{{one_hash}}"


# Replace 2. Used is 40 of 50: a door that asked for the whole length
# (40 + 20 > 50) would answer 507 here. The growth is 0, so it is
# admitted, and the OLDEST version gives way afterwards.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{ann}}
Tus-Resumable: 1.0.0
Upload-Length: 20
Upload-Metadata: filename dHEtdmlkZW8ubXA0,folder_id {{home_b64}}
Content-Type: application/offset+octet-stream
`tq-content-thr-cccc!`

HTTP 201
[Asserts]
header "X-OxiCloud-Save-Kind" == "updated"
header "X-OxiCloud-File-Id" == "{{f_id}}"


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "{{two_hash}}"


GET {{base_url}}/api/auth/me
Authorization: Bearer {{ann}}
[Options]
retry: 30
retry-interval: 100ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 40


GET {{base_url}}/api/files/{{f_id}}
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
body == "tq-content-thr-cccc!"


# A NEW file whose content does not fit beside the current content is
# refused when the upload is created, and costs no history.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{ann}}
Tus-Resumable: 1.0.0
Upload-Length: 40
Upload-Metadata: filename dHEtb3RoZXIubXA0,folder_id {{home_b64}}

HTTP 507
[Asserts]
header "Location" not exists


GET {{base_url}}/api/files/{{f_id}}/versions
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$" count == 1


# Cleanup.
DELETE {{base_url}}/api/admin/users/{{ann_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
