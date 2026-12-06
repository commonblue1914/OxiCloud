# =============================================================
# OxiCloud — file version history (`/api/files/{id}/versions`)
# =============================================================
# docs/architecture/file-versions.md. Multi-tenant fork, M2 phase A.
#
# Pins the wire contract and the M2 gate "restore exact prior bytes and
# permissions":
#   * every content change keeps the replaced bytes as a version, and a
#     same-content rewrite keeps none;
#   * a version downloads byte-for-byte (BLAKE3 pinned);
#   * restore installs the old bytes on the SAME file id, so the grants on
#     it survive, and the replaced content becomes a version in turn;
#   * Read on the file lists and downloads history, Update restores and
#     deletes; a stranger gets 404 for all four;
#   * a version id only names a version together with its own file.
#
# Self-contained: own users and files, removed at the end. No assertion
# counts rows globally.
# =============================================================


# ─────────────────────────────────────────────────────────────
# 0 — Admin creates two fixture users.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "fv-ann", "password": "FvAnnPassword1!", "email": "fv-ann@example.com", "role": "user" }

HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "fv-bo", "password": "FvBoPassword1!", "email": "fv-bo@example.com", "role": "user" }

HTTP 201
[Captures]
bo_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "fv-ann", "password": "FvAnnPassword1!" }

HTTP 200
[Captures]
ann_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "fv-bo", "password": "FvBoPassword1!" }

HTTP 200
[Captures]
bo_token: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{ann_token}}

HTTP 200
[Captures]
ann_home: jsonpath "$[0].id"


# ─────────────────────────────────────────────────────────────
# 1 — A new file has no history.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{ann_home}}
file: file,fixtures/version-v1.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"
[Asserts]
jsonpath "$.content_hash" == "3df1705616de31d9588dd654d7fed332a5d6e38e0116d747fb979800cd6920aa"


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 0


# ─────────────────────────────────────────────────────────────
# 2 — Each content change keeps what it replaced, newest first.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 200


PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Captures]
v2_id: jsonpath "$[0].id"
v1_id: jsonpath "$[1].id"
[Asserts]
jsonpath "$" count == 2
jsonpath "$[0].file_id" == "{{file_id}}"
jsonpath "$[0].content_hash" == "84d3a666f73a723880fb80ad64cac09d38234fb717bd24ceb332674a07784023"
jsonpath "$[0].size" == 42
jsonpath "$[0].mime_type" == "text/plain"
jsonpath "$[0].modified_by" == "{{ann_id}}"
jsonpath "$[0].superseded_by" == "{{ann_id}}"
jsonpath "$[1].content_hash" == "3df1705616de31d9588dd654d7fed332a5d6e38e0116d747fb979800cd6920aa"


# A rewrite with identical bytes changes nothing restorable: no version.
# (Regression guard for the reference accounting in `swap_blob_hash`:
# a same-content swap must release its surplus reference, not keep it as
# a duplicate version.)
PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{ann_token}}
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2


# ─────────────────────────────────────────────────────────────
# 3 — A version downloads byte-for-byte, as an attachment.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}/content
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
header "Content-Type" startsWith "text/plain"
header "Content-Disposition" startsWith "attachment"
header "X-Content-Hash" == "3df1705616de31d9588dd654d7fed332a5d6e38e0116d747fb979800cd6920aa"
body == "file-versions fixture: content number one\n"
bytes count == 42


# ─────────────────────────────────────────────────────────────
# 4 — A stranger learns nothing: 404 on every door, the same answer
#     as a file that does not exist.
# ─────────────────────────────────────────────────────────────
GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{bo_token}}

HTTP 404


GET {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}/content
Authorization: Bearer {{bo_token}}

HTTP 404


POST {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}/restore
Authorization: Bearer {{bo_token}}

HTTP 404


DELETE {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}
Authorization: Bearer {{bo_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# 5 — A viewer reads history but cannot change it.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/grants
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{
  "subject":  { "type": "user", "id": "{{bo_id}}" },
  "resource": { "type": "file", "id": "{{file_id}}" },
  "role":     "viewer"
}

HTTP 201


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{bo_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2


GET {{base_url}}/api/files/{{file_id}}/versions/{{v2_id}}/content
Authorization: Bearer {{bo_token}}

HTTP 200
[Asserts]
body == "file-versions fixture: content number two\n"


POST {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}/restore
Authorization: Bearer {{bo_token}}

HTTP 403


DELETE {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}
Authorization: Bearer {{bo_token}}

HTTP 403


# ─────────────────────────────────────────────────────────────
# 6 — Restore: the old bytes come back on the same file id, the
#     content they replaced becomes a version, and the grant holds.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/{{file_id}}/versions/{{v1_id}}/restore
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$.id" == "{{file_id}}"
jsonpath "$.content_hash" == "3df1705616de31d9588dd654d7fed332a5d6e38e0116d747fb979800cd6920aa"
jsonpath "$.size" == 42


GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
body == "file-versions fixture: content number one\n"


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 3
# Newest: the v3 content the restore replaced.
jsonpath "$[0].content_hash" == "d741a46cdbf5d3de4e785b6e8c598c5deca03ca7b015322c2fe284e6fae07045"
# The restored version stays in history; restoring does not consume it.
jsonpath "$[2].id" == "{{v1_id}}"


# Bo's viewer grant was on the file id, which restore kept.
GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{bo_token}}

HTTP 200
[Asserts]
body == "file-versions fixture: content number one\n"


# ─────────────────────────────────────────────────────────────
# 7 — A version id names a version only together with its file.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann_token}}
[MultipartFormData]
folder_id: {{ann_home}}
file: file,fixtures/version-v2.txt; text/plain

HTTP 201
[Captures]
other_file_id: jsonpath "$.id"


GET {{base_url}}/api/files/{{other_file_id}}/versions/{{v1_id}}/content
Authorization: Bearer {{ann_token}}

HTTP 404


POST {{base_url}}/api/files/{{other_file_id}}/versions/{{v1_id}}/restore
Authorization: Bearer {{ann_token}}

HTTP 404


DELETE {{base_url}}/api/files/{{other_file_id}}/versions/{{v1_id}}
Authorization: Bearer {{ann_token}}

HTTP 404


GET {{base_url}}/api/files/{{file_id}}/versions/not-a-uuid/content
Authorization: Bearer {{ann_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# 8 — Delete one version; it is gone, a second delete is 404.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/files/{{file_id}}/versions/{{v2_id}}
Authorization: Bearer {{ann_token}}

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{ann_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$[*].id" not contains "{{v2_id}}"


DELETE {{base_url}}/api/files/{{file_id}}/versions/{{v2_id}}
Authorization: Bearer {{ann_token}}

HTTP 404


# ─────────────────────────────────────────────────────────────
# 9 — Cleanup.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{ann_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{bo_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
