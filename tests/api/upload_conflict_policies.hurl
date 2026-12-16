# =============================================================
# OxiCloud — Conflict rules on the existing upload doors
# =============================================================
# Multi-tenant fork, M2 phase D. The rules and each door's default:
# docs/architecture/resumable-uploads.md § Conflict handling.
#
# Two additions, both opt-in. Every default below is what the door did
# before, and is pinned next to the new option so a change of default
# fails here.
#
#   on_conflict = replace   (creating a file whose name is taken)
#       POST /api/files/upload, POST /api/files/by-hash
#       default stays `fail` (409)
#
#   on_stale = conflicted_copy   (updating a file that changed since the
#   caller last read it; default stays 412)
#       PUT /api/files/{id}/content     field `on_stale` or the header
#       PUT /webdav/...                 header X-OxiCloud-On-Stale
#       PUT /remote.php/dav/files/...   header X-OxiCloud-On-Stale
#     The stale content is stored NEXT to the file as
#     "<name> (conflicted copy <date> <user>).<ext>", the addressed file
#     is untouched, and the answer is 201 with X-OxiCloud-Save-Kind.
#
# The tus door's own conflict handling is in tus_resumable_upload.hurl.
# Self-contained: own users, deleted at the end.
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
{ "username": "ucp_ann", "password": "UcpPassword1!", "email": "ucp_ann@example.com", "role": "user" }

HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "ucp_bo", "password": "UcpPassword1!", "email": "ucp_bo@example.com", "role": "user" }

HTTP 201
[Captures]
bo_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ucp_ann", "password": "UcpPassword1!" }

HTTP 200
[Captures]
ann: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ucp_bo", "password": "UcpPassword1!" }

HTTP 200
[Captures]
bo: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{ann}}

HTTP 200
[Captures]
ann_home: jsonpath "$[0].id"


POST {{base_url}}/api/folders
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "name": "ucp-root", "parent_id": "{{ann_home}}" }

HTTP 201
[Captures]
root: jsonpath "$.id"


# ─────────────────────────────────────────────────────────────
# 1 — on_conflict=replace on the REST create doors.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann}}
[MultipartFormData]
folder_id: {{root}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
hello_id: jsonpath "$.id"
hello_hash: jsonpath "$.content_hash"


# Unchanged: the same content under the same name is not a conflict (the
# door answers with the file that is already there).
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann}}
[MultipartFormData]
folder_id: {{root}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Asserts]
jsonpath "$.id" == "{{hello_id}}"


# An unknown rule is a 400, not a silent default.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann}}
[MultipartFormData]
folder_id: {{root}}
on_conflict: bogus
file: file,fixtures/hello.txt; text/plain

HTTP 400


# replace with no file of that name is a plain create. (It also makes
# ann an owner of the canary's content, which by-hash below requires.)
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann}}
[MultipartFormData]
folder_id: {{root}}
on_conflict: replace
file: file,fixtures/content-canary.txt; text/plain

HTTP 201
[Captures]
canary_hash: jsonpath "$.content_hash"
[Asserts]
jsonpath "$.name" == "content-canary.txt"


# by-hash, different content onto hello.txt: 409 by default, and with
# replace the existing file takes the new content and keeps its id.
POST {{base_url}}/api/files/by-hash
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "name": "hello.txt", "folder_id": "{{root}}", "hash": "{{canary_hash}}" }

HTTP 409
[Asserts]
jsonpath "$.error_type" == "AlreadyExists"


POST {{base_url}}/api/files/by-hash
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "name": "hello.txt", "folder_id": "{{root}}", "hash": "{{canary_hash}}", "on_conflict": "replace" }

HTTP 201
[Asserts]
jsonpath "$.id" == "{{hello_id}}"
jsonpath "$.name" == "hello.txt"
jsonpath "$.content_hash" == "{{canary_hash}}"


# The multipart door, different content (hello.txt now holds the
# canary's): 409 by default, nothing changed.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann}}
[MultipartFormData]
folder_id: {{root}}
file: file,fixtures/hello.txt; text/plain

HTTP 409
[Asserts]
jsonpath "$.error_type" == "AlreadyExists"


GET {{base_url}}/api/files/{{hello_id}}?metadata=true
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$.content_hash" == "{{canary_hash}}"


# replace: same id, new content.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{ann}}
[MultipartFormData]
folder_id: {{root}}
on_conflict: replace
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Asserts]
jsonpath "$.id" == "{{hello_id}}"
jsonpath "$.content_hash" == "{{hello_hash}}"


GET {{base_url}}/api/folders/{{root}}/resources?resource_types=file
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 2


# replace needs the right to change the file it lands on: bo has none
# in ann's folder, and gets the same 404 as for a folder that is not
# there.
POST {{base_url}}/api/files/upload
Authorization: Bearer {{bo}}
[MultipartFormData]
folder_id: {{root}}
on_conflict: replace
file: file,fixtures/content-canary.txt; text/plain

HTTP 404


# ─────────────────────────────────────────────────────────────
# 2 — on_stale on PUT /api/files/{id}/content.
# ─────────────────────────────────────────────────────────────
# Default: a stale base is 412 and the file is untouched.
PUT {{base_url}}/api/files/{{hello_id}}/content
Authorization: Bearer {{ann}}
[MultipartFormData]
expected_hash: {{canary_hash}}
file: file,fixtures/version-v1.txt; text/plain

HTTP 412


PUT {{base_url}}/api/files/{{hello_id}}/content
Authorization: Bearer {{ann}}
[MultipartFormData]
expected_hash: {{canary_hash}}
on_stale: bogus
file: file,fixtures/version-v1.txt; text/plain

HTTP 400


# conflicted_copy as a form field (before `file`).
PUT {{base_url}}/api/files/{{hello_id}}/content
Authorization: Bearer {{ann}}
[MultipartFormData]
expected_hash: {{canary_hash}}
on_stale: conflicted_copy
file: file,fixtures/version-v1.txt; text/plain

HTTP 201
[Captures]
copy1_id: jsonpath "$.id"
[Asserts]
header "X-OxiCloud-Save-Kind" == "conflicted_copy"
jsonpath "$.id" != "{{hello_id}}"
jsonpath "$.folder_id" == "{{root}}"
jsonpath "$.name" matches "^hello \\(conflicted copy \\d{4}-\\d{2}-\\d{2} ucp_ann\\)\\.txt$"


GET {{base_url}}/api/files/{{hello_id}}?metadata=true
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$.content_hash" == "{{hello_hash}}"
jsonpath "$.name" == "hello.txt"


# The same again as a header, with If-Match: a second copy the same day
# gets the next free name.
PUT {{base_url}}/api/files/{{hello_id}}/content
Authorization: Bearer {{ann}}
If-Match: "{{canary_hash}}"
X-OxiCloud-On-Stale: conflicted_copy
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 201
[Asserts]
header "X-OxiCloud-Save-Kind" == "conflicted_copy"
jsonpath "$.id" != "{{copy1_id}}"
jsonpath "$.name" matches "^hello \\(conflicted copy \\d{4}-\\d{2}-\\d{2} ucp_ann\\) \\(2\\)\\.txt$"


# The base is current: the option changes nothing, an ordinary update.
PUT {{base_url}}/api/files/{{hello_id}}/content
Authorization: Bearer {{ann}}
[MultipartFormData]
expected_hash: {{hello_hash}}
on_stale: conflicted_copy
file: file,fixtures/version-v3.txt; text/plain

HTTP 200
[Captures]
hello_hash2: jsonpath "$.content_hash"
[Asserts]
header "X-OxiCloud-Save-Kind" == "updated"
jsonpath "$.id" == "{{hello_id}}"


# bo cannot leave copies in ann's folder by naming her file.
PUT {{base_url}}/api/files/{{hello_id}}/content
Authorization: Bearer {{bo}}
[MultipartFormData]
expected_hash: {{canary_hash}}
on_stale: conflicted_copy
file: file,fixtures/version-v1.txt; text/plain

HTTP 404


GET {{base_url}}/api/folders/{{root}}/resources?resource_types=file
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 4


# ─────────────────────────────────────────────────────────────
# 3 — WebDAV PUT.
# ─────────────────────────────────────────────────────────────
PUT {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`dav one`

HTTP 201
[Captures]
dav_etag: header "ETag"


# Default: stale If-Match is 412.
PUT {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}
If-Match: "not-the-current-etag"
Content-Type: text/plain
`dav stale`

HTTP 412


PUT {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}
If-Match: "not-the-current-etag"
X-OxiCloud-On-Stale: bogus
Content-Type: text/plain
`dav stale`

HTTP 400


PUT {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}
If-Match: "not-the-current-etag"
X-OxiCloud-On-Stale: conflicted_copy
Content-Type: text/plain
`dav stale`

HTTP 201
[Captures]
dav_copy_id: header "X-OxiCloud-File-Id"
[Asserts]
header "X-OxiCloud-Save-Kind" == "conflicted_copy"
header "ETag" exists
header "ETag" != "{{dav_etag}}"


GET {{base_url}}/api/files/{{dav_copy_id}}?metadata=true
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$.name" matches "^dav \\(conflicted copy \\d{4}-\\d{2}-\\d{2} ucp_ann\\)\\.txt$"
jsonpath "$.folder_id" == "{{root}}"


GET {{base_url}}/api/files/{{dav_copy_id}}
Authorization: Bearer {{ann}}

HTTP 200
`dav stale`


GET {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
header "ETag" == "{{dav_etag}}"
body == "dav one"


# If-Match holds: the header changes nothing, an ordinary overwrite.
PUT {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}
If-Match: {{dav_etag}}
X-OxiCloud-On-Stale: conflicted_copy
Content-Type: text/plain
`dav two`

HTTP 204
[Asserts]
header "X-OxiCloud-Save-Kind" not exists


GET {{base_url}}/webdav/ucp-root/dav.txt
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
body == "dav two"


# ─────────────────────────────────────────────────────────────
# 4 — Nextcloud WebDAV PUT.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "label": "upload_conflict_policies hurl" }

HTTP 200
[Captures]
nc_user: jsonpath "$.username"
nc_pass: jsonpath "$.password"


PUT {{base_url}}/remote.php/dav/files/{{nc_user}}/ucp-root/nc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_user}}: {{nc_pass}}
`nc one`

HTTP 201
[Captures]
nc_etag: header "ETag"


PUT {{base_url}}/remote.php/dav/files/{{nc_user}}/ucp-root/nc.txt
If-Match: "not-the-current-etag"
Content-Type: text/plain
[BasicAuth]
{{nc_user}}: {{nc_pass}}
`nc stale`

HTTP 412


PUT {{base_url}}/remote.php/dav/files/{{nc_user}}/ucp-root/nc.txt
If-Match: "not-the-current-etag"
X-OxiCloud-On-Stale: conflicted_copy
Content-Type: text/plain
[BasicAuth]
{{nc_user}}: {{nc_pass}}
`nc stale`

HTTP 201
[Captures]
nc_copy_id: header "X-OxiCloud-File-Id"
[Asserts]
header "X-OxiCloud-Save-Kind" == "conflicted_copy"
header "ETag" exists


GET {{base_url}}/api/files/{{nc_copy_id}}?metadata=true
Authorization: Bearer {{ann}}

HTTP 200
[Asserts]
jsonpath "$.name" matches "^nc \\(conflicted copy \\d{4}-\\d{2}-\\d{2} ucp_ann\\)\\.txt$"


GET {{base_url}}/remote.php/dav/files/{{nc_user}}/ucp-root/nc.txt
[BasicAuth]
{{nc_user}}: {{nc_pass}}

HTTP 200
[Asserts]
body == "nc one"


# ─────────────────────────────────────────────────────────────
# 5 — Cleanup.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{ann_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{bo_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
