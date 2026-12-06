# =============================================================
# OxiCloud multi-tenant — backend reclaim, run for every tenant
# =============================================================
# The blob GC (16_gc.hurl) never unlinks: it records the intent in
# storage.pending_actions, tenant-scoped, and `backend_reclaim` acts on
# it. The platform triggers it once; the scheduler runs it per tenant,
# so A's intent is drained under A's context through the tenant-routed
# backend, and B's identical blob is left alone (run.sh checks the
# files on disk).
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "password": "RootPassword1!" }
HTTP 200
[Captures]
root_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/jobs/backend_reclaim/trigger
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP *
[Asserts]
status >= 200
status < 300
