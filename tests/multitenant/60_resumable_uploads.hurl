# =============================================================
# OxiCloud multi-tenant — resumable uploads (tus) (M2 phase D)
# =============================================================
# Runs after 50_links_and_drops.hurl, which created tenant L with a
# 100-byte quota. docs/architecture/resumable-uploads.md. The scenario
# pins:
#   1. an upload exists only in the tenant it was created in. On
#      another tenant's hostname its id is a 404 on every verb, for a
#      member of that tenant, exactly as an id nobody has;
#   2. inside the tenant, only the creator;
#   3. a session of one tenant is not a credential for another's
#      upload URL (401, before anything tus);
#   4. an upload cannot be aimed at another tenant's folder or file;
#   5. both tenants complete an upload of the same name independently,
#      and each file is readable only in its tenant;
#   6. a tenant's quota refuses an upload when it is created (507);
#   7. every refusal is audited with its real reason (run.sh greps the
#      server log), though the caller saw the same 404;
#   8. a tenant's administrators list and remove that tenant's
#      unfinished uploads and no other tenant's; a plain user neither.
# It leaves one unfinished upload in A and one in B for run.sh, which
# checks the rows, the per-tenant byte directories, and then expiry
# (61_resumable_expiry.hurl).
#
# Cookies: Hurl's jar follows the Host header, so every login below is
# followed by a throwaway login and logout on the same hostname, which
# leaves the jar without a session cookie there (see
# 50_links_and_drops.hurl). All requests authenticate by Bearer token.
#
# Bodies: `tus-part-one-` + `tus-part-two-` (A), `tus-b-content` (B).
# Metadata values are base64, spelled out next to each use.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "username": "tusmate", "password": "TusMatePassword1!", "email": "tusmate@a.test", "role": "user" }
HTTP 201

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "tusmate", "password": "TusMatePassword1!" }
HTTP 200
[Captures]
mate_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
throwaway_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/logout
Host: {{a_host}}
Authorization: Bearer {{throwaway_token}}
HTTP 200

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
throwaway_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/logout
Host: {{b_host}}
Authorization: Bearer {{throwaway_token}}
HTTP 200

POST {{base_url}}/api/auth/login
Host: {{l_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordL1!" }
HTTP 200
[Captures]
l_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{l_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordL1!" }
HTTP 200
[Captures]
throwaway_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/logout
Host: {{l_host}}
Authorization: Bearer {{throwaway_token}}
HTTP 200

GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_home: jsonpath "$[0].id"

POST {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "name": "tus-mt", "parent_id": "{{a_home}}" }
HTTP 201
[Captures]
a_folder: jsonpath "$.id"
a_folder_b64: jsonpath "$.id" utf8Encode base64Encode

GET {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_home: jsonpath "$[0].id"

POST {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "name": "tus-mt", "parent_id": "{{b_home}}" }
HTTP 201
[Captures]
b_folder_b64: jsonpath "$.id" utf8Encode base64Encode

GET {{base_url}}/api/folders
Host: {{l_host}}
Authorization: Bearer {{l_token}}
HTTP 200
[Captures]
l_home_b64: jsonpath "$[0].id" utf8Encode base64Encode


# ── A creates an upload and sends the first half ("tus-mt.txt") ──────
POST {{base_url}}/api/uploads/tus
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLW10LnR4dA==,folder_id {{a_folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`
HTTP 201
[Captures]
up: header "Location"
[Asserts]
header "Upload-Offset" == "13"

# CANARY: no Bearer token, no cookie: anonymous, refused before tus.
HEAD {{base_url}}{{up}}
Host: {{a_host}}
Tus-Resumable: 1.0.0
HTTP 401


# ── 1. Another tenant: a member of B, on B's hostname ────────────────
HEAD {{base_url}}{{up}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
HTTP 404
[Asserts]
header "Upload-Offset" not exists

PATCH {{base_url}}{{up}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`
HTTP 404
[Asserts]
header "Upload-Offset" not exists

DELETE {{base_url}}{{up}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
HTTP 404

# An id nobody has: the same answer.
HEAD {{base_url}}/api/uploads/tus/00000000-0000-4000-8000-000000000000
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
HTTP 404


# ── 2. Same tenant, not the creator ──────────────────────────────────
HEAD {{base_url}}{{up}}
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
Tus-Resumable: 1.0.0
HTTP 404

DELETE {{base_url}}{{up}}
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
Tus-Resumable: 1.0.0
HTTP 404


# ── 3. A's session on B's hostname, B's on A's ───────────────────────
HEAD {{base_url}}{{up}}
Host: {{b_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
HTTP 401

PATCH {{base_url}}{{up}}
Host: {{a_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`
HTTP 401

POST {{base_url}}/api/uploads/tus
Host: {{platform_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLW10LnR4dA==,folder_id {{a_folder_b64}}
HTTP 401


# ── 4. B aims an upload at A's folder ────────────────────────────────
POST {{base_url}}/api/uploads/tus
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLW10LnR4dA==,folder_id {{a_folder_b64}}
HTTP 404
[Asserts]
header "Location" not exists


# Nothing above moved A's upload.
HEAD {{base_url}}{{up}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
HTTP 200
[Asserts]
header "Upload-Offset" == "13"
header "X-OxiCloud-Upload-State" == "active"


# ── 5. Both tenants finish an upload of the same name ────────────────
POST {{base_url}}/api/uploads/tus
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLW10LnR4dA==,folder_id {{b_folder_b64}}
Content-Type: application/offset+octet-stream
`tus-b-content`
HTTP 201
[Captures]
b_up: header "Location"
b_file: header "X-OxiCloud-File-Id"
[Asserts]
header "X-OxiCloud-Save-Kind" == "created"

PATCH {{base_url}}{{up}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`
HTTP 204
[Captures]
a_file: header "X-OxiCloud-File-Id"
a_file_b64: header "X-OxiCloud-File-Id" utf8Encode base64Encode
[Asserts]
header "X-OxiCloud-Save-Kind" == "created"
header "X-OxiCloud-Upload-State" == "completed"

GET {{base_url}}/api/files/{{a_file}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
`tus-part-one-tus-part-two-`

GET {{base_url}}/api/files/{{b_file}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
`tus-b-content`

# Each file is the other tenant's 404, and so is the completed upload.
GET {{base_url}}/api/files/{{a_file}}?metadata=true
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

GET {{base_url}}/api/files/{{b_file}}?metadata=true
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

HEAD {{base_url}}{{b_up}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
HTTP 404

# B cannot aim an upload at A's file either (file_id).
POST {{base_url}}/api/uploads/tus
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: file_id {{a_file_b64}}
HTTP 404


# ── 6. Tenant L has a 100-byte quota: refused when created ───────────
POST {{base_url}}/api/uploads/tus
Host: {{l_host}}
Authorization: Bearer {{l_token}}
Tus-Resumable: 1.0.0
Upload-Length: 500
Upload-Metadata: filename dHVzLW10LnR4dA==,folder_id {{l_home_b64}}
HTTP 507
[Asserts]
header "Location" not exists
header "Tus-Resumable" == "1.0.0"


# ── 7. The other refusals, for their audit lines ─────────────────────
# Name taken (A already has tus-mt.txt) and the client asked for
# on_conflict=fail ("ZmFpbA=="). Without it the default is a new version.
POST {{base_url}}/api/uploads/tus
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: filename dHVzLW10LnR4dA==,folder_id {{a_folder_b64}},on_conflict ZmFpbA==
HTTP 409

# No size cap on this door: an absurd length is refused by the QUOTA
# (507), not by a maximum size (413).
POST {{base_url}}/api/uploads/tus
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Length: 99999999999999
Upload-Metadata: filename dHVzLWIudHh0,folder_id {{a_folder_b64}}
HTTP 507
[Asserts]
header "Tus-Max-Size" not exists

# A base that is not the file's current content.
POST {{base_url}}/api/uploads/tus
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Length: 13
Upload-Metadata: file_id {{a_file_b64}}
If-Match: "0000000000000000000000000000000000000000000000000000000000000000"
HTTP 412


# ── Left for run.sh: one unfinished upload in A ("tus-expire.txt"),
#    one in B ("tus-b.txt"), 13 of 26 bytes each ───────────────────────
POST {{base_url}}/api/uploads/tus
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWV4cGlyZS50eHQ=,folder_id {{a_folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`
HTTP 201
[Asserts]
header "Upload-Offset" == "13"

# A checksum that does not match (on the upload that stays unfinished).
POST {{base_url}}/api/uploads/tus
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLWIudHh0,folder_id {{b_folder_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`
HTTP 201
[Captures]
b_keep: header "Location"

PATCH {{base_url}}{{b_keep}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Upload-Checksum: sha1 RAJzW5j6toBOS/Gk8L/cUBqk+gI=
Content-Type: application/offset+octet-stream
`tus-part-two-`
HTTP 460

HEAD {{base_url}}{{b_keep}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Tus-Resumable: 1.0.0
HTTP 200
[Asserts]
header "Upload-Offset" == "13"


# ── 8. Administrators: their own tenant's unfinished uploads, only ───
# tusmate (a plain user of A) starts an upload in their own home
# ("tus-mate.txt", base64 below).
GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
HTTP 200
[Captures]
mate_home_b64: jsonpath "$[0].id" utf8Encode base64Encode

POST {{base_url}}/api/uploads/tus
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
Tus-Resumable: 1.0.0
Upload-Length: 26
Upload-Metadata: filename dHVzLW1hdGUudHh0,folder_id {{mate_home_b64}}
Content-Type: application/offset+octet-stream
`tus-part-one-`
HTTP 201
[Captures]
mate_up: header "Location"
mate_up_id: header "Location" regex "/api/uploads/tus/(.+)$"

# Not an administrator: refused, in their own tenant too.
GET {{base_url}}/api/admin/tenant/uploads
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
HTTP 403

DELETE {{base_url}}/api/admin/tenant/uploads?expired=true
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
HTTP 403

# B's administrator, on B's hostname: the list is B's alone...
GET {{base_url}}/api/admin/tenant/uploads?limit=1000
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items[*].id" not contains "{{mate_up_id}}"
jsonpath "$.items[*].filename" not contains "tus-mate.txt"
jsonpath "$.items[*].filename" not contains "tus-expire.txt"
jsonpath "$.items[*].filename" contains "tus-b.txt"
jsonpath "$.items" count == 1

# ...A's upload is the 404 of an id nobody has...
DELETE {{base_url}}/api/admin/tenant/uploads/{{mate_up_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

# ...and clearing "all expired" clears nothing of A's.
DELETE {{base_url}}/api/admin/tenant/uploads?expired=true
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.removed" == 0

# A's session is not a credential on B's hostname for this either.
GET {{base_url}}/api/admin/tenant/uploads
Host: {{b_host}}
Authorization: Bearer {{a_token}}
HTTP 401

HEAD {{base_url}}{{mate_up}}
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
Tus-Resumable: 1.0.0
HTTP 200
[Asserts]
header "Upload-Offset" == "13"

# A's administrator sees both of A's unfinished uploads, with who
# created each, and none of B's.
GET {{base_url}}/api/admin/tenant/uploads?limit=1000
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 2
jsonpath "$.items[*].filename" contains "tus-mate.txt"
jsonpath "$.items[*].filename" contains "tus-expire.txt"
jsonpath "$.items[*].filename" not contains "tus-b.txt"
jsonpath "$.items[?(@.id == '{{mate_up_id}}')].offset" == 13

# Seeing is not continuing: the administrator is not the creator.
PATCH {{base_url}}{{mate_up}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`
HTTP 404

# Removing it: gone for its creator. (run.sh checks the row, the bytes
# and the audit line.)
DELETE {{base_url}}/api/admin/tenant/uploads/{{mate_up_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 204

HEAD {{base_url}}{{mate_up}}
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
Tus-Resumable: 1.0.0
HTTP 404
