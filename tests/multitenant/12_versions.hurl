# =============================================================
# OxiCloud multi-tenant — file versions stay inside their tenant (M2)
# =============================================================
# Runs after 10_two_tenants.hurl. A and B each create a file with the
# SAME two contents in the same order, so each holds a version with the
# same content hash. The scenario pins:
#   * B cannot list, download, restore or delete A's history by file id,
#     version id, or a mix of its own file id and A's version id — every
#     door answers 404, as for an id that does not exist;
#   * deleting A's version leaves B's identical version intact and
#     byte-exact (history is per tenant, like the blobs under it);
#   * restore works inside a tenant.
# run.sh checks the version rows in the database after this file.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_home: jsonpath "$[0].id"

GET {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_home: jsonpath "$[0].id"


# ── 1. Each tenant writes the same two contents ──────────────

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/versioned-1.txt; text/plain
HTTP 201
[Captures]
a_file: jsonpath "$.id"

PUT {{base_url}}/api/files/{{a_file}}/content
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
file: file,fixtures/versioned-2.txt; text/plain
HTTP 200

POST {{base_url}}/api/files/upload
Host: {{b_host}}
Authorization: Bearer {{b_token}}
[MultipartFormData]
folder_id: {{b_home}}
file: file,fixtures/versioned-1.txt; text/plain
HTTP 201
[Captures]
b_file: jsonpath "$.id"

PUT {{base_url}}/api/files/{{b_file}}/content
Host: {{b_host}}
Authorization: Bearer {{b_token}}
[MultipartFormData]
file: file,fixtures/versioned-2.txt; text/plain
HTTP 200

GET {{base_url}}/api/files/{{a_file}}/versions
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_version: jsonpath "$[0].id"
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "d58415c92f341258d4d8e3c750785a1abc41f470596d81512ecd868c0d0b735a"

GET {{base_url}}/api/files/{{b_file}}/versions
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_version: jsonpath "$[0].id"
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "d58415c92f341258d4d8e3c750785a1abc41f470596d81512ecd868c0d0b735a"


# ── 2. B reaches none of A's history ─────────────────────────

GET {{base_url}}/api/files/{{a_file}}/versions
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

GET {{base_url}}/api/files/{{a_file}}/versions/{{a_version}}/content
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

POST {{base_url}}/api/files/{{a_file}}/versions/{{a_version}}/restore
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

DELETE {{base_url}}/api/files/{{a_file}}/versions/{{a_version}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

# B's own file id with A's version id: authorizing B's file must not
# authorize a version that belongs to another tenant's file.
GET {{base_url}}/api/files/{{b_file}}/versions/{{a_version}}/content
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

POST {{base_url}}/api/files/{{b_file}}/versions/{{a_version}}/restore
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

DELETE {{base_url}}/api/files/{{b_file}}/versions/{{a_version}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

# A's token is not accepted on B's hostname for history either.
GET {{base_url}}/api/files/{{a_file}}/versions
Host: {{b_host}}
Authorization: Bearer {{a_token}}
HTTP 401


# ── 3. A deletes its version; B's identical one is untouched ─

DELETE {{base_url}}/api/files/{{a_file}}/versions/{{a_version}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 204

GET {{base_url}}/api/files/{{a_file}}/versions
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 0

GET {{base_url}}/api/files/{{b_file}}/versions/{{b_version}}/content
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
header "X-Content-Hash" == "d58415c92f341258d4d8e3c750785a1abc41f470596d81512ecd868c0d0b735a"
body == "multi-tenant versions: first content\n"


# ── 4. Restore works inside a tenant ─────────────────────────

POST {{base_url}}/api/files/{{b_file}}/versions/{{b_version}}/restore
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.id" == "{{b_file}}"
jsonpath "$.content_hash" == "d58415c92f341258d4d8e3c750785a1abc41f470596d81512ecd868c0d0b735a"

GET {{base_url}}/api/files/{{b_file}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
body == "multi-tenant versions: first content\n"

# A still has its own current content, unaffected by B's restore.
GET {{base_url}}/api/files/{{a_file}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
body == "multi-tenant versions: second content\n"
