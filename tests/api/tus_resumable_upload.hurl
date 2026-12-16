# =============================================================
# OxiCloud — Resumable uploads (tus 1.0.0) on /api/uploads/tus
# =============================================================
# Multi-tenant fork, M2 phase D. Design, status codes and headers:
# docs/architecture/resumable-uploads.md.
#
# What is pinned here, in order:
#   1. discovery (OPTIONS) and version negotiation (412 + Tus-Version)
#   2. creation refusals: 400 (headers, metadata), 507 (quota: there is
#      no size cap by default), 404 (a folder the caller cannot write)
#   3. creation, HEAD, and every PATCH refusal: 415, 400, 409 (+ the real
#      Upload-Offset), 460 (checksum), 413 (more bytes than declared)
#   4. creator-only access: another user gets the 404 of an unknown id
#   5. completion: the last byte stores the file; HEAD and a repeated
#      PATCH on a completed upload answer the same file
#   6. conflict rules for a NEW file: replace as a new version (THE
#      DEFAULT), fail (409, at creation and at completion), rename; a
#      folder of that name is never replaced
#   7. conflict rules for a NEW VERSION: stale base 412 (at creation and
#      at completion), conflicted copy
#   8. termination (DELETE) and the zero-length upload
#   8b. OpenCloud client metadata: mtime (seconds), checksum, adler32
#   8c. administrators: list and remove unfinished uploads (allowed and
#       refused callers); the deadline fixed at creation is pinned in 3
#
# Not here, and where instead:
#   - resume after a request that was CUT OFF, and expiry:
#     tests/api/tus_resume_check.sh (needs a client that hangs up, and
#     the database clock)
#   - audit reasons of the refusals: tests/multitenant/run.sh (the API
#     suite does not keep the server log)
#   - real concurrency: resumable_upload_service_it.rs
#
# Self-contained: own users (deleted at the end, which hands their files
# to the admin) and own folder.
#
# Upload-Metadata values are base64; the constant ones are spelled out
# next to each use, the ids are encoded with `utf8Encode base64Encode`.
# Bodies: `tus-part-one-` and `tus-part-two-`, 13 bytes each.
#   sha1(part one)  = RAJzW5j6toBOS/Gk8L/cUBqk+gI=
#   sha256(part two)= XECReCZWJaYaOgS5UX11JX/3I8ukc5GFlg16SZ2IIt4=
#   md5(both)       = kauP6JE/uPSkn8VVdukGag==
# =============================================================


# ─────────────────────────────────────────────────────────────
# 0 — Admin, two users, alice's folder.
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
{ "username": "tus_alice", "password": "TusPassword1!", "email": "tus_alice@example.com", "role": "user" }

HTTP 201
[Captures]
alice_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "tus_bob", "password": "TusPassword1!", "email": "tus_bob@example.com", "role": "user" }

HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "tus_alice", "password": "TusPassword1!" }

HTTP 200
[Captures]
alice: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "tus_bob", "password": "TusPassword1!" }

HTTP 200
[Captures]
bob: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{alice}}

HTTP 200
[Captures]
alice_home: jsonpath "$[0].id"


GET {{base_url}}/api/folders
Authorization: Bearer {{bob}}

HTTP 200
[Captures]
bob_home_b64: jsonpath "$[0].id" utf8Encode base64Encode


POST {{base_url}}/api/folders
Authorization: Bearer {{alice}}
Content-Type: application/json
{ "name": "tus-root", "parent_id": "{{alice_home}}" }

HTTP 201
[Captures]
folder: jsonpath "$.id"
folder_b64: jsonpath "$.id" utf8Encode base64Encode


# ─────────────────────────────────────────────────────────────
# 1 — Discovery and version negotiation.
# ─────────────────────────────────────────────────────────────
OPTIONS {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}

HTTP 204
[Asserts]
header "Tus-Resumable" == "1.0.0"
header "Tus-Version" == "1.0.0"
header "Tus-Extension" == "creation,creation-with-upload,expiration,termination,checksum"
# No size cap by default (as in OpenCloud): the header is only sent when
# the operator set OXICLOUD_TUS_MAX_UPLOAD_SIZE.
header "Tus-Max-Size" not exists
header "Tus-Checksum-Algorithm" contains "sha1"
header "Tus-Checksum-Algorithm" contains "sha256"
header "Tus-Checksum-Algorithm" contains "adler32"


# No Tus-Resumable: 412, and the version this server speaks.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}}

HTTP 412
[Asserts]
header "Tus-Version" == "1.0.0"
jsonpath "$.error_type" == "UnsupportedTusVersion"


POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 0.2.2
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}}

HTTP 412
[Asserts]
header "Tus-Version" == "1.0.0"


# ─────────────────────────────────────────────────────────────
# 2 — Creation refusals.
# ─────────────────────────────────────────────────────────────
# No Upload-Length.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}}

HTTP 400
[Asserts]
header "Tus-Resumable" == "1.0.0"


# Upload-Defer-Length is not offered (not in Tus-Extension).
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Defer-Length: 1
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}}

HTTP 400


# Neither folder_id nor file_id.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0

HTTP 400


# folder_id is not a UUID ("not-a-uuid").
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id bm90LWEtdXVpZA==

HTTP 400


# A value that is not base64.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename !!!!,folder_id {{folder_b64}}

HTTP 400


# on_conflict "bogus".
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}},on_conflict Ym9ndXM=

HTTP 400


# on_stale applies to file_id uploads only ("conflicted_copy").
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}},on_stale Y29uZmxpY3RlZF9jb3B5

HTTP 400


# No filename for a new file.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: folder_id {{folder_b64}}

HTTP 400


# 20 GB, twice the size the other doors take. There is no size cap on
# this door: what refuses it is the QUOTA (a test user has 10 GiB), so
# the answer is 507, not 413. Pins the default Coleman chose on
# 2026-12-07 (same as OpenCloud): before, this was 413 + Tus-Max-Size.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 20000000000
Upload-Metadata: filename dHVzLWJpZy5iaW4=,folder_id {{folder_b64}}

HTTP 507
[Asserts]
header "Tus-Max-Size" not exists
header "Location" not exists


# A malformed whole-file checksum ("sha1 zz") is refused at creation,
# not after every byte has been sent.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWJhZC50eHQ=,folder_id {{folder_b64}},checksum c2hhMSB6eg==

HTTP 400
[Asserts]
header "Location" not exists


# A folder alice cannot write (bob's home): the 404 of a folder that
# does not exist, and no upload is created.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{bob_home_b64}}

HTTP 404
[Asserts]
header "Location" not exists


# ─────────────────────────────────────────────────────────────
# 3 — Create, HEAD, and the PATCH refusals.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}},filetype dGV4dC9wbGFpbg==,source_modified_at MTcwNDA2NzIwMDAwMA==

HTTP 201
[Captures]
up: header "Location"
expires: header "Upload-Expires"
[Asserts]
header "Tus-Resumable" == "1.0.0"
header "Location" matches "^/api/uploads/tus/[0-9a-f-]{36}$"
header "Upload-Offset" == "0"
header "Upload-Expires" matches "^[A-Z][a-z]{2}, \\d{2} [A-Z][a-z]{2} \\d{4} \\d{2}:\\d{2}:\\d{2} GMT$"
header "X-OxiCloud-Upload-State" == "active"
header "X-OxiCloud-File-Id" not exists


HEAD {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Tus-Resumable" == "1.0.0"
header "Upload-Offset" == "0"
header "Upload-Length" == "26"
header "Upload-Metadata" contains "filename dHVzLWEudHh0"
header "Upload-Expires" exists
header "Cache-Control" == "no-store"
header "X-OxiCloud-Upload-State" == "active"


HEAD {{base_url}}{{up}}
Authorization: Bearer {{alice}}

HTTP 412
[Asserts]
header "Tus-Version" == "1.0.0"


# Wrong Content-Type.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Content-Type: text/plain
`tus-part-one-`

HTTP 415


# No Upload-Offset.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 400


# An offset the upload is not at: 409, and where it really is.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 5
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 409
[Asserts]
header "Upload-Offset" == "0"
jsonpath "$.error_type" == "OffsetMismatch"


# A checksum that does not match the body: 460, and the bytes are NOT
# kept (the digest below is of part two).
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Upload-Checksum: sha1 huxQ7dbnicrzu2MoCQ3iGHyjyCs=
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 460
[Asserts]
header "Tus-Resumable" == "1.0.0"
jsonpath "$.error_type" == "ChecksumMismatch"


HEAD {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Upload-Offset" == "0"


# An algorithm this server does not offer: 400, and the ones it does.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Upload-Checksum: crc32 AAAAAA==
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 400
[Asserts]
header "Tus-Checksum-Algorithm" contains "sha1"


# Part one, with its real sha1. More than a second after creation, so
# an expiry that slides with activity would show: the deadline is fixed
# when the upload is created (OpenCloud's rule), and this response must
# repeat exactly the one creation gave.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Upload-Checksum: sha1 RAJzW5j6toBOS/Gk8L/cUBqk+gI=
Content-Type: application/offset+octet-stream
[Options]
delay: 1200
`tus-part-one-`

HTTP 204
[Asserts]
header "Tus-Resumable" == "1.0.0"
header "Upload-Offset" == "13"
header "Upload-Expires" == "{{expires}}"
header "X-OxiCloud-Upload-State" == "active"
header "X-OxiCloud-File-Id" not exists


# The same request again (a client that never saw the 204): 409 with the
# offset to continue from, and nothing is stored twice.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 409
[Asserts]
header "Upload-Offset" == "13"


# More bytes than the upload declared: refused whole, offset unchanged.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-and-then-some-more`

HTTP 413


HEAD {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Upload-Offset" == "13"


# ─────────────────────────────────────────────────────────────
# 4 — Only the creator. Bob gets the 404 of an id that does not exist,
#     on every verb, and alice's upload is untouched.
# ─────────────────────────────────────────────────────────────
HEAD {{base_url}}{{up}}
Authorization: Bearer {{bob}}
Tus-Resumable: 1.0.0

HTTP 404
[Asserts]
header "Upload-Offset" not exists


PATCH {{base_url}}{{up}}
Authorization: Bearer {{bob}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`

HTTP 404
[Asserts]
header "Upload-Offset" not exists


DELETE {{base_url}}{{up}}
Authorization: Bearer {{bob}}
Tus-Resumable: 1.0.0

HTTP 404


# The admin is not the creator either.
HEAD {{base_url}}{{up}}
Authorization: Bearer {{admin_token}}
Tus-Resumable: 1.0.0

HTTP 404


# An id nobody has, and one that is not an id.
HEAD {{base_url}}/api/uploads/tus/00000000-0000-4000-8000-000000000000
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 404


HEAD {{base_url}}/api/uploads/tus/not-an-id
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 404


HEAD {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Upload-Offset" == "13"


# ─────────────────────────────────────────────────────────────
# 5 — The last byte stores the file.
# ─────────────────────────────────────────────────────────────
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Upload-Checksum: sha256 XECReCZWJaYaOgS5UX11JX/3I8ukc5GFlg16SZ2IIt4=
Content-Type: application/offset+octet-stream
`tus-part-two-`

HTTP 204
[Captures]
a_id: header "X-OxiCloud-File-Id"
a_id_b64: header "X-OxiCloud-File-Id" utf8Encode base64Encode
a_hash: header "X-OxiCloud-Content-Hash"
[Asserts]
header "Upload-Offset" == "26"
header "X-OxiCloud-Upload-State" == "completed"
header "X-OxiCloud-Save-Kind" == "created"
# What OpenCloud's clients read off the completing response.
header "OC-FileId" == "{{a_id}}"
header "ETag" matches "^\".+\"$"


GET {{base_url}}/api/files/{{a_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.name" == "tus-a.txt"
jsonpath "$.size" == 26
jsonpath "$.folder_id" == "{{folder}}"
jsonpath "$.mime_type" == "text/plain"
jsonpath "$.content_hash" == "{{a_hash}}"
jsonpath "$.modified_at" == "2024-01-01T00:00:00Z"


GET {{base_url}}/api/files/{{a_id}}
Authorization: Bearer {{alice}}

HTTP 200
`tus-part-one-tus-part-two-`


# A completed upload still answers its creator, with the file it became.
HEAD {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Upload-Offset" == "26"
header "Upload-Length" == "26"
header "X-OxiCloud-Upload-State" == "completed"
header "X-OxiCloud-File-Id" == "{{a_id}}"


# A client that lost the final 204 retries with an empty PATCH: same
# file, no second one.
PATCH {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 26
Content-Type: application/offset+octet-stream

HTTP 204
[Asserts]
header "Upload-Offset" == "26"
header "X-OxiCloud-File-Id" == "{{a_id}}"


GET {{base_url}}/api/folders/{{folder}}/resources?resource_types=file
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.name" == "tus-a.txt"


# ─────────────────────────────────────────────────────────────
# 6 — A new file whose name is taken.
# ─────────────────────────────────────────────────────────────
# on_conflict=fail ("ZmFpbA=="): refused at creation, before a byte is
# sent. No longer the default; a client has to ask for it.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}},on_conflict ZmFpbA==

HTTP 409
[Asserts]
header "Location" not exists


# rename, whole body in the creating request (creation-with-upload).
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}},on_conflict cmVuYW1l
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 201
[Captures]
renamed_id: header "X-OxiCloud-File-Id"
[Asserts]
header "Location" exists
header "Upload-Offset" == "13"
header "X-OxiCloud-Upload-State" == "completed"
header "X-OxiCloud-Save-Kind" == "renamed"


GET {{base_url}}/api/files/{{renamed_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.name" == "tus-a (2).txt"
jsonpath "$.id" != "{{a_id}}"


# THE DEFAULT (no on_conflict): the existing file gets the new content
# as a new version and keeps its id. This is what OpenCloud does with a
# taken name, and what Coleman chose on 2026-12-07; before, the default
# was the 409 above.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-two-`

HTTP 201
[Captures]
a_hash2: header "X-OxiCloud-Content-Hash"
[Asserts]
header "X-OxiCloud-File-Id" == "{{a_id}}"
header "OC-FileId" == "{{a_id}}"
header "X-OxiCloud-Save-Kind" == "updated"


GET {{base_url}}/api/files/{{a_id}}
Authorization: Bearer {{alice}}

HTTP 200
`tus-part-two-`


# The content it replaced is kept as a version, not lost.
GET {{base_url}}/api/files/{{a_id}}/versions
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
body contains "{{a_hash}}"


# Spelled out (on_conflict=replace) it is the same thing.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWEudHh0,folder_id {{folder_b64}},on_conflict cmVwbGFjZQ==
Content-Type: application/offset+octet-stream
`tus-part-two-`

HTTP 201
[Asserts]
header "X-OxiCloud-File-Id" == "{{a_id}}"


# "Replace" only ever replaces a FILE. A folder of that name is left
# exactly as it is: OxiCloud lets a file and a folder share a name on
# every upload door, so the upload creates a file beside it (a new id,
# save kind "created") and the folder is still there afterwards.
POST {{base_url}}/api/folders
Authorization: Bearer {{alice}}
Content-Type: application/json
{ "name": "tus-dir", "parent_id": "{{folder}}" }

HTTP 201
[Captures]
dir_id: jsonpath "$.id"


POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWRpcg==,folder_id {{folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 201
[Asserts]
header "X-OxiCloud-Save-Kind" == "created"
header "X-OxiCloud-File-Id" != "{{dir_id}}"


GET {{base_url}}/api/folders/{{dir_id}}
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.name" == "tus-dir"


# on_conflict=fail and the name is taken WHILE the upload is in flight:
# creation passes, the completion is refused with 409, the bytes are
# kept, and an empty PATCH naming a rule finishes it.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLXJhY2UudHh0,folder_id {{folder_b64}},on_conflict ZmFpbA==

HTTP 201
[Captures]
race: header "Location"


PUT {{base_url}}/webdav/tus-root/tus-race.txt
Authorization: Bearer {{alice}}
Content-Type: text/plain
`first writer`

HTTP 201


PATCH {{base_url}}{{race}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 409
[Asserts]
header "Tus-Resumable" == "1.0.0"
header "Upload-Offset" == "13"
header "X-OxiCloud-File-Id" not exists


HEAD {{base_url}}{{race}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Upload-Offset" == "13"
header "X-OxiCloud-Upload-State" == "active"


# The same empty retry without a rule is refused the same way.
PATCH {{base_url}}{{race}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream

HTTP 409


PATCH {{base_url}}{{race}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
X-OxiCloud-On-Conflict: bogus
Content-Type: application/offset+octet-stream

HTTP 400


PATCH {{base_url}}{{race}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
X-OxiCloud-On-Conflict: rename
Content-Type: application/offset+octet-stream

HTTP 204
[Captures]
race_id: header "X-OxiCloud-File-Id"
[Asserts]
header "X-OxiCloud-Save-Kind" == "renamed"
header "X-OxiCloud-Upload-State" == "completed"


GET {{base_url}}/api/files/{{race_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.name" == "tus-race (2).txt"


# The first writer's file is what it was.
GET {{base_url}}/webdav/tus-root/tus-race.txt
Authorization: Bearer {{alice}}

HTTP 200
`first writer`


# ─────────────────────────────────────────────────────────────
# 7 — A new version of a file (file_id).
# ─────────────────────────────────────────────────────────────
# A base that is already stale is refused at creation.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: file_id {{a_id_b64}}
If-Match: "{{a_hash}}"

HTTP 412
[Asserts]
header "Location" not exists


# With the current base: created; the file is then changed by someone
# else before the last byte arrives.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: file_id {{a_id_b64}}
If-Match: "{{a_hash2}}"

HTTP 201
[Captures]
ver: header "Location"


PUT {{base_url}}/api/files/{{a_id}}/content
Authorization: Bearer {{alice}}
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain

HTTP 200
[Captures]
a_hash3: jsonpath "$.content_hash"
a_hash3_b64: jsonpath "$.content_hash" utf8Encode base64Encode


PATCH {{base_url}}{{ver}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Upload-Checksum: md5 kauP6JE/uPSkn8VVdukGag==
Content-Type: application/offset+octet-stream
`tus-part-one-tus-part-two-`

HTTP 412
[Asserts]
header "Upload-Offset" == "26"
jsonpath "$.error_type" == "PreconditionFailed"


# Nothing was overwritten.
GET {{base_url}}/api/files/{{a_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.content_hash" == "{{a_hash3}}"
jsonpath "$.size" == 32


# Keep both: the upload becomes a conflicted copy beside the file.
PATCH {{base_url}}{{ver}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 26
X-OxiCloud-On-Stale: conflicted_copy
Content-Type: application/offset+octet-stream

HTTP 204
[Captures]
copy_id: header "X-OxiCloud-File-Id"
[Asserts]
header "X-OxiCloud-Save-Kind" == "conflicted_copy"
header "X-OxiCloud-File-Id" != "{{a_id}}"


GET {{base_url}}/api/files/{{copy_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.name" matches "^tus-a \\(conflicted copy \\d{4}-\\d{2}-\\d{2} tus_alice\\)\\.txt$"
jsonpath "$.size" == 26
jsonpath "$.folder_id" == "{{folder}}"


GET {{base_url}}/api/files/{{a_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.content_hash" == "{{a_hash3}}"


# With the current base and no change in between: a plain new version,
# same id.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: file_id {{a_id_b64}},base_hash {{a_hash3_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 201
[Asserts]
header "X-OxiCloud-File-Id" == "{{a_id}}"
header "X-OxiCloud-Save-Kind" == "updated"


GET {{base_url}}/api/files/{{a_id}}
Authorization: Bearer {{alice}}

HTTP 200
`tus-part-one-`


# Bob cannot aim an upload at alice's file: 404, no upload.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{bob}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: file_id {{a_id_b64}}

HTTP 404
[Asserts]
header "Location" not exists


# ─────────────────────────────────────────────────────────────
# 8 — Termination, and the empty upload.
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWNhbmNlbC50eHQ=,folder_id {{folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 201
[Captures]
cancel: header "Location"
[Asserts]
header "Upload-Offset" == "13"
header "X-OxiCloud-Upload-State" == "active"


DELETE {{base_url}}{{cancel}}
Authorization: Bearer {{alice}}

HTTP 412


DELETE {{base_url}}{{cancel}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 204
[Asserts]
header "Tus-Resumable" == "1.0.0"


HEAD {{base_url}}{{cancel}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 404


PATCH {{base_url}}{{cancel}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`

HTTP 404


DELETE {{base_url}}{{cancel}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 404


# It left no file behind.
GET {{base_url}}/api/folders/{{folder}}/resources?resource_types=file
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.items[*].resource.name" not contains "tus-cancel.txt"


# Upload-Length 0 is a complete upload the moment it is created.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 0
Upload-Metadata: filename dHVzLWVtcHR5LnR4dA==,folder_id {{folder_b64}}

HTTP 201
[Captures]
empty_id: header "X-OxiCloud-File-Id"
[Asserts]
header "Upload-Offset" == "0"
header "X-OxiCloud-Upload-State" == "completed"
header "X-OxiCloud-Save-Kind" == "created"


GET {{base_url}}/api/files/{{empty_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.name" == "tus-empty.txt"
jsonpath "$.size" == 0


# ─────────────────────────────────────────────────────────────
# 8b — What OpenCloud's clients send: `mtime` in Unix SECONDS, a
#      whole-file `checksum` ("<algorithm> <hex>"), adler32.
# ─────────────────────────────────────────────────────────────
# mtime 1704067200 = 2024-01-01T00:00:00Z; checksum = sha1 of the body.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLW1ldGEudHh0,folder_id {{folder_b64}},mtime MTcwNDA2NzIwMA==,checksum c2hhMSA0NDAyNzM1Yjk4ZmFiNjgwNGU0YmYxYTRmMGJmZGM1MDFhYTRmYTAy
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 201
[Captures]
meta_id: header "X-OxiCloud-File-Id"
[Asserts]
header "X-OxiCloud-Upload-State" == "completed"
header "X-OxiCloud-Save-Kind" == "created"


# Read as seconds: 2024. (Read as milliseconds it would be January 1970.)
GET {{base_url}}/api/files/{{meta_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.modified_at" == "2024-01-01T00:00:00Z"


# The declared checksum is of part ONE, the body is part two: the
# completion is refused with 460 and the upload is discarded whole. No
# file, and nothing left to resume.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWJhZC50eHQ=,folder_id {{folder_b64}},checksum c2hhMSA0NDAyNzM1Yjk4ZmFiNjgwNGU0YmYxYTRmMGJmZGM1MDFhYTRmYTAy
Content-Type: application/offset+octet-stream
`tus-part-two-`

HTTP 460
[Captures]
bad: header "Location"
[Asserts]
header "X-OxiCloud-File-Id" not exists


HEAD {{base_url}}{{bad}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 404


GET {{base_url}}/api/folders/{{folder}}/resources?resource_types=file
Authorization: Bearer {{alice}}

HTTP 200
[Asserts]
jsonpath "$.items[*].resource.name" not contains "tus-bad.txt"


# adler32, the checksum OpenCloud uses by default: per request
# (Upload-Checksum, base64 of the four bytes) and for the whole file
# (metadata, hex). A wrong one is 460 and keeps nothing.
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLWFkbGVyLnR4dA==,folder_id {{folder_b64}},checksum YWRsZXIzMiAyM2NjMDRkZA==

HTTP 201
[Captures]
adler: header "Location"


PATCH {{base_url}}{{adler}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Upload-Checksum: adler32 JA8E9Q==
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 460
[Asserts]
header "Upload-Offset" not exists


PATCH {{base_url}}{{adler}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Upload-Checksum: adler32 I8wE3Q==
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 204
[Asserts]
header "X-OxiCloud-Upload-State" == "completed"
header "X-OxiCloud-Save-Kind" == "created"


# ─────────────────────────────────────────────────────────────
# 8c — Administrators see and remove unfinished uploads; nobody else
#      does, and seeing is not continuing (section 4: the admin's HEAD
#      and PATCH on alice's upload are 404).
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/uploads/tus
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWFkbWluLnR4dA==,folder_id {{folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`

HTTP 201
[Captures]
adm: header "Location"
adm_id: header "Location" regex "/api/uploads/tus/(.+)$"


# Refused callers: a user who is not an administrator, on all three.
# Without these an allowed-only test would pass with no gate at all.
GET {{base_url}}/api/admin/tenant/uploads
Authorization: Bearer {{alice}}

HTTP 403


DELETE {{base_url}}/api/admin/tenant/uploads/{{adm_id}}
Authorization: Bearer {{bob}}

HTTP 403


DELETE {{base_url}}/api/admin/tenant/uploads?expired=true
Authorization: Bearer {{bob}}

HTTP 403


# The allowed caller.
GET {{base_url}}/api/admin/tenant/uploads?limit=1000
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.items[?(@.id == '{{adm_id}}')].filename" == "tus-admin.txt"
jsonpath "$.items[?(@.id == '{{adm_id}}')].user_id" == "{{alice_id}}"
jsonpath "$.items[?(@.id == '{{adm_id}}')].offset" == 13
jsonpath "$.items[?(@.id == '{{adm_id}}')].length" == 26
jsonpath "$.items[?(@.id == '{{adm_id}}')].expired" == false
# Completed uploads are not "unfinished".
jsonpath "$.items[*].state" not contains "completed"


GET {{base_url}}/api/admin/tenant/uploads?expired=true&limit=1000
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.items[*].id" not contains "{{adm_id}}"


# Bulk removal is for expired uploads only, and says so.
DELETE {{base_url}}/api/admin/tenant/uploads
Authorization: Bearer {{admin_token}}

HTTP 400


# It does not touch an upload that has not expired.
DELETE {{base_url}}/api/admin/tenant/uploads?expired=true
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.failed" == 0


HEAD {{base_url}}{{adm}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 200
[Asserts]
header "Upload-Offset" == "13"


DELETE {{base_url}}/api/admin/tenant/uploads/{{adm_id}}
Authorization: Bearer {{admin_token}}

HTTP 204


# Gone for its creator too, and for a second removal.
HEAD {{base_url}}{{adm}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 404


DELETE {{base_url}}/api/admin/tenant/uploads/{{adm_id}}
Authorization: Bearer {{admin_token}}

HTTP 404


DELETE {{base_url}}/api/admin/tenant/uploads/not-an-id
Authorization: Bearer {{admin_token}}

HTTP 404


# Deleting a COMPLETED upload removes the upload record, never the file.
DELETE {{base_url}}{{up}}
Authorization: Bearer {{alice}}
Tus-Resumable: 1.0.0

HTTP 204


GET {{base_url}}/api/files/{{a_id}}?metadata=true
Authorization: Bearer {{alice}}

HTTP 200


# ─────────────────────────────────────────────────────────────
# 9 — Cleanup.
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/admin/users/{{alice_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{bob_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
