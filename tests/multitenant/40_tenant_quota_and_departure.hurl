# =============================================================
# OxiCloud multi-tenant — tenant storage quota and owner departure
# (M2 phase B)
# =============================================================
# Runs after 30_membership.hurl, with `tenant_a_id` and `q_host` set by
# run.sh. A fresh tenant Q is created here so its quota can be small
# without touching tenants A and B. The scenario pins:
#   1. the platform operator sets Q's quota; Q's owner reads it on
#      Q's hostname; A's owner cannot reach the platform API;
#   2. a write that would take Q past its quota is refused (507);
#   3. a save over the quota is NOT refused for history: the oldest
#      version is pruned instead, and the current content is untouched;
#   4. lifting the quota lifts the refusal; A never had one;
#   5. owner departure stays inside the tenant: a successor from
#      another tenant is refused, an admin of another tenant cannot
#      act on Q's users, and a delete hands the drive to a successor
#      in Q.
# run.sh checks the departure and quota rows in the database, and the
# audit lines in the server log, after this file.
#
# Fixtures quota-{1,2,3}.txt are 60 bytes each; Q's quota is 100.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "password": "RootPassword1!" }
HTTP 200
[Captures]
root_token: jsonpath "$.access_token"

POST {{base_url}}/api/platform/tenants
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "slug": "tenant-q", "display_name": "Tenant Q", "hostnames": ["{{q_host}}"],
  "owner_username": "owner", "owner_email": "owner@q.test", "owner_password": "OwnerPasswordQ1!" }
HTTP 201
[Captures]
tenant_q_id: jsonpath "$.tenant.id"


# ── 1. The quota is the platform's to set ────────────────────

PUT {{base_url}}/api/platform/tenants/{{tenant_q_id}}/quota
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "quota_bytes": 100 }
HTTP 200
[Asserts]
jsonpath "$.tenant_id" == "{{tenant_q_id}}"
jsonpath "$.quota_bytes" == 100
jsonpath "$.current_bytes" == 0
jsonpath "$.available_bytes" == 100

POST {{base_url}}/api/auth/login
Host: {{q_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordQ1!" }
HTTP 200
[Captures]
q_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"
a_owner_id: jsonpath "$.user.full.user.id"

# Q's administrators see Q's quota, on Q's hostname.
GET {{base_url}}/api/admin/tenant/storage
Host: {{q_host}}
Authorization: Bearer {{q_token}}
HTTP 200
[Asserts]
jsonpath "$.tenant_id" == "{{tenant_q_id}}"
jsonpath "$.quota_bytes" == 100

# A tenant's owner is not the platform operator: no platform API on a
# tenant hostname, so no reading (or setting) another tenant's quota.
GET {{base_url}}/api/platform/tenants/{{tenant_q_id}}/storage
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

PUT {{base_url}}/api/platform/tenants/{{tenant_q_id}}/quota
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "quota_bytes": 1 }
HTTP 404


# ── 2. A write past the quota is refused ─────────────────────

GET {{base_url}}/api/folders
Host: {{q_host}}
Authorization: Bearer {{q_token}}
HTTP 200
[Captures]
q_home: jsonpath "$[0].id"

POST {{base_url}}/api/files/upload
Host: {{q_host}}
Authorization: Bearer {{q_token}}
[MultipartFormData]
folder_id: {{q_home}}
file: file,fixtures/quota-1.txt; text/plain
HTTP 201
[Captures]
q_file: jsonpath "$.id"

# 60 + 60 > 100. The first upload's usage lands on a background task;
# the delay lets the counters include it.
POST {{base_url}}/api/files/upload
Host: {{q_host}}
Authorization: Bearer {{q_token}}
[Options]
delay: 1000ms
[MultipartFormData]
folder_id: {{q_home}}
file: file,fixtures/quota-3.txt; text/plain
HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


# ── 3. A save is not refused for history: the oldest goes ────

# Same size, so it adds no current content. It keeps the old content
# as a version (60 + 60 = 120 > 100), and that version is pruned.
PUT {{base_url}}/api/files/{{q_file}}/content
Host: {{q_host}}
Authorization: Bearer {{q_token}}
[MultipartFormData]
file: file,fixtures/quota-2.txt; text/plain
HTTP 200

GET {{base_url}}/api/files/{{q_file}}/versions
Host: {{q_host}}
Authorization: Bearer {{q_token}}
[Options]
retry: 20
retry-interval: 250
HTTP 200
[Asserts]
jsonpath "$" count == 0

GET {{base_url}}/api/files/{{q_file}}
Host: {{q_host}}
Authorization: Bearer {{q_token}}
HTTP 200
[Asserts]
body == "multi-tenant quota fixture, sixty bytes in all: content two\n"

GET {{base_url}}/api/admin/tenant/storage
Host: {{q_host}}
Authorization: Bearer {{q_token}}
[Options]
retry: 20
retry-interval: 250
HTTP 200
[Asserts]
jsonpath "$.current_bytes" == 60
jsonpath "$.version_bytes" == 0
jsonpath "$.available_bytes" == 40


# ── 4. Lifting the quota lifts the refusal ───────────────────

PUT {{base_url}}/api/platform/tenants/{{tenant_q_id}}/quota
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "quota_bytes": null }
HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == null

POST {{base_url}}/api/files/upload
Host: {{q_host}}
Authorization: Bearer {{q_token}}
[MultipartFormData]
folder_id: {{q_home}}
file: file,fixtures/quota-3.txt; text/plain
HTTP 201

# Tenant A never had a quota; Q's did not touch it.
GET {{base_url}}/api/platform/tenants/{{tenant_a_id}}/storage
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == null


# ── 5. Owner departure stays inside the tenant ───────────────

POST {{base_url}}/api/admin/users
Host: {{q_host}}
Authorization: Bearer {{q_token}}
Content-Type: application/json
{ "username": "qa", "password": "QaPassword1!", "email": "qa@q.test", "role": "user" }
HTTP 201
[Captures]
qa_id: jsonpath "$.user.id"

POST {{base_url}}/api/admin/users
Host: {{q_host}}
Authorization: Bearer {{q_token}}
Content-Type: application/json
{ "username": "qs", "password": "QsPassword1!", "email": "qs@q.test", "role": "user" }
HTTP 201
[Captures]
qs_id: jsonpath "$.user.id"

POST {{base_url}}/api/admin/users
Host: {{q_host}}
Authorization: Bearer {{q_token}}
Content-Type: application/json
{ "username": "qb", "password": "QbPassword1!", "email": "qb@q.test", "role": "user" }
HTTP 201
[Captures]
qb_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Host: {{q_host}}
Content-Type: application/json
{ "username": "qa", "password": "QaPassword1!" }
HTTP 200
[Captures]
qa_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Host: {{q_host}}
Authorization: Bearer {{qa_token}}
HTTP 200
[Captures]
qa_home: jsonpath "$[0].id"

POST {{base_url}}/api/files/upload
Host: {{q_host}}
Authorization: Bearer {{qa_token}}
[MultipartFormData]
folder_id: {{qa_home}}
file: file,fixtures/quota-1.txt; text/plain
HTTP 201
[Captures]
qa_file: jsonpath "$.id"

POST {{base_url}}/api/auth/login
Host: {{q_host}}
Content-Type: application/json
{ "username": "qs", "password": "QsPassword1!" }
HTTP 200
[Captures]
qs_token: jsonpath "$.access_token"

# A's owner, a real user, is not a user of Q: refused as unknown.
PUT {{base_url}}/api/admin/users/{{qa_id}}/active
Host: {{q_host}}
Authorization: Bearer {{q_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{a_owner_id}}" }
HTTP 400

DELETE {{base_url}}/api/admin/users/{{qa_id}}?successor_id={{a_owner_id}}
Host: {{q_host}}
Authorization: Bearer {{q_token}}
HTTP 400

# A's owner cannot act on Q's users from A's hostname: they do not exist
# there.
DELETE {{base_url}}/api/admin/users/{{qa_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

POST {{base_url}}/api/admin/users/{{qa_id}}/handover
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{}
HTTP 404

# qa is still active after every refusal.
POST {{base_url}}/api/auth/login
Host: {{q_host}}
Content-Type: application/json
{ "username": "qa", "password": "QaPassword1!" }
HTTP 200

# Deactivation gives qs custody ...
PUT {{base_url}}/api/admin/users/{{qa_id}}/active
Host: {{q_host}}
Authorization: Bearer {{q_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{qs_id}}" }
HTTP 200

GET {{base_url}}/api/files/{{qa_file}}
Host: {{q_host}}
Authorization: Bearer {{qs_token}}
HTTP 200
[Asserts]
body == "multi-tenant quota fixture, sixty bytes in all: content one\n"

# ... and the delete hands the drive to qs, whole.
DELETE {{base_url}}/api/admin/users/{{qa_id}}?successor_id={{qs_id}}
Host: {{q_host}}
Authorization: Bearer {{q_token}}
HTTP 200

GET {{base_url}}/api/drives
Host: {{q_host}}
Authorization: Bearer {{qs_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$[*].name" contains "qa's files"

GET {{base_url}}/api/files/{{qa_file}}
Host: {{q_host}}
Authorization: Bearer {{qs_token}}
HTTP 200

# qb is left deactivated, qs holding custody: run.sh checks that the
# custody record is Q's.
POST {{base_url}}/api/auth/login
Host: {{q_host}}
Content-Type: application/json
{ "username": "qb", "password": "QbPassword1!" }
HTTP 200
[Captures]
qb_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Host: {{q_host}}
Authorization: Bearer {{qb_token}}
HTTP 200

PUT {{base_url}}/api/admin/users/{{qb_id}}/active
Host: {{q_host}}
Authorization: Bearer {{q_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{qs_id}}" }
HTTP 200
