# =============================================================
# OxiCloud — tenant storage quota: the API surface
# =============================================================
# docs/architecture/storage-quotas.md § Tenant quota. The platform
# operator (Owner role, platform tenant) sets a tenant's quota with
# PUT /api/platform/tenants/{id}/quota and reads any tenant's usage;
# a tenant's own administrators read theirs at
# GET /api/admin/tenant/storage. A single-tenant install is the
# default tenant, so the same endpoints apply to it.
#
# Enforcement (a write refused at the quota, history pruned before a
# save is refused) is pinned in tests/multitenant/40_tenant_quota_and_
# departure.hurl, on a tenant created for it. Not here: a quota near
# the default tenant's usage would prune OTHER scenarios' version
# history (setting a quota prunes the tenant down to it) and refuse
# their uploads. The quota set below is 1 PiB, which neither prunes
# nor refuses anything, and is lifted again at the end.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"


# No quota: unlimited, nothing available to report.
GET {{base_url}}/api/admin/tenant/storage
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.tenant_id" == "00000000-0000-4000-8000-000000000001"
jsonpath "$.quota_bytes" == null
jsonpath "$.available_bytes" == null
jsonpath "$.used_bytes" isInteger
jsonpath "$.version_bytes" isInteger
jsonpath "$.current_bytes" isInteger


GET {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/storage
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == null


# ── validation ──────────────────────────────────────────────
PUT {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": -1 }

HTTP 400


# Closed body: a misspelt field is not read as "lift the quota".
PUT {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota": 1000 }

HTTP 422


PUT {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-0000000000ff/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 1000 }

HTTP 404


GET {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-0000000000ff/storage
Authorization: Bearer {{admin_token}}

HTTP 404


# ── set, read back from both sides, lift ────────────────────
PUT {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 1125899906842624 }

HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == 1125899906842624
jsonpath "$.available_bytes" isInteger
jsonpath "$.available_bytes" > 0


GET {{base_url}}/api/admin/tenant/storage
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == 1125899906842624


# 0 lifts it, as null does.
PUT {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 0 }

HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == null
jsonpath "$.available_bytes" == null


# ── who may ─────────────────────────────────────────────────
POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "tq-admin", "password": "TqAdminPassword1!", "email": "tq-admin@example.com", "role": "admin" }

HTTP 201
[Captures]
tq_admin_id: jsonpath "$.user.id"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "tq-user", "password": "TqUserPassword1!", "email": "tq-user@example.com", "role": "user" }

HTTP 201
[Captures]
tq_user_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "tq-admin", "password": "TqAdminPassword1!" }

HTTP 200
[Captures]
tq_admin_token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "tq-user", "password": "TqUserPassword1!" }

HTTP 200
[Captures]
tq_user_token: jsonpath "$.access_token"


# A tenant administrator sees the tenant's usage ...
GET {{base_url}}/api/admin/tenant/storage
Authorization: Bearer {{tq_admin_token}}

HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == null


# ... but does not set quotas: that is the platform Owner's.
PUT {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/quota
Authorization: Bearer {{tq_admin_token}}
Content-Type: application/json
{ "quota_bytes": 1 }

HTTP 403


GET {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/storage
Authorization: Bearer {{tq_admin_token}}

HTTP 403


# A plain user sees neither.
GET {{base_url}}/api/admin/tenant/storage
Authorization: Bearer {{tq_user_token}}

HTTP 403


# Still unlimited: none of the refused calls set anything.
GET {{base_url}}/api/admin/tenant/storage
Authorization: Bearer {{admin_token}}

HTTP 200
[Asserts]
jsonpath "$.quota_bytes" == null


DELETE {{base_url}}/api/admin/users/{{tq_admin_id}}
Authorization: Bearer {{admin_token}}

HTTP 200


DELETE {{base_url}}/api/admin/users/{{tq_user_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
