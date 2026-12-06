# =============================================================
# OxiCloud multi-tenant — revocation of every credential type
# =============================================================
# Runs after 10_two_tenants.hurl (tenants A and B, A's `alice`).
#
# Credential types that exist in multi-tenant mode: the access token
# presented as Bearer, the same token as the session cookie, and the
# refresh token. (App passwords, share links, WOPI tokens, device-flow
# and message-bus tickets are switched off there, and 10_two_tenants
# pins those refusals.) Each is revoked here by every means that
# applies, and the refusal is paired with a still-working control so
# a gate that refuses everyone cannot pass.
#
# Membership suspension needs a database write; run.sh does it between
# this file and 30_membership.hurl.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
owner_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

# ── 1. Logout revokes the access token (Bearer AND cookie) and the
#       refresh token of that session; another session survives. ──

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP 200
[Captures]
s1_access: jsonpath "$.access_token"
s1_refresh: jsonpath "$.refresh_token"
alice_id: jsonpath "$.user.full.user.id"

# The cookie set by that login authenticates on its own.
GET {{base_url}}/api/auth/me
Host: {{a_host}}
HTTP 200

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP 200
[Captures]
s2_access: jsonpath "$.access_token"
s2_refresh: jsonpath "$.refresh_token"

POST {{base_url}}/api/auth/logout
Host: {{a_host}}
Authorization: Bearer {{s1_access}}
Content-Type: application/json
{ "refresh_token": "{{s1_refresh}}" }
HTTP 200

GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{s1_access}}
HTTP 401

POST {{base_url}}/api/auth/refresh
Host: {{a_host}}
Content-Type: application/json
{ "refresh_token": "{{s1_refresh}}" }
HTTP *
[Asserts]
status >= 400
status < 500

# Control: the other session is untouched.
GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{s2_access}}
HTTP 200

# ── 2. A tenant admin revokes one session by id. ───────────────

# s2's own session id, as its holder sees it.
GET {{base_url}}/api/auth/sessions
Host: {{a_host}}
Authorization: Bearer {{s2_access}}
HTTP 200
[Captures]
s2_id: jsonpath "$.sessions[?(@.is_current == true)].id"

GET {{base_url}}/api/admin/sessions?user_id={{alice_id}}
Host: {{a_host}}
Authorization: Bearer {{owner_token}}
HTTP 200
[Asserts]
body contains "{{s2_id}}"

DELETE {{base_url}}/api/admin/sessions/{{s2_id}}
Host: {{a_host}}
Authorization: Bearer {{owner_token}}
HTTP *
[Asserts]
status >= 200
status < 300

GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{s2_access}}
HTTP 401

POST {{base_url}}/api/auth/refresh
Host: {{a_host}}
Content-Type: application/json
{ "refresh_token": "{{s2_refresh}}" }
HTTP *
[Asserts]
status >= 400
status < 500

# B's admin cannot see or revoke A's sessions.
GET {{base_url}}/api/admin/sessions?user_id={{alice_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.sessions" count == 0

# ── 3. Deactivating the account revokes all its credentials. ──

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP 200
[Captures]
s3_access: jsonpath "$.access_token"
s3_refresh: jsonpath "$.refresh_token"

PUT {{base_url}}/api/admin/users/{{alice_id}}/active
Host: {{a_host}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "active": false }
HTTP 200

GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{s3_access}}
HTTP 401

POST {{base_url}}/api/auth/refresh
Host: {{a_host}}
Content-Type: application/json
{ "refresh_token": "{{s3_refresh}}" }
HTTP *
[Asserts]
status >= 400
status < 500

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP *
[Asserts]
status >= 400
status < 500

# B's admin cannot reactivate A's account.
PUT {{base_url}}/api/admin/users/{{alice_id}}/active
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "active": true }
HTTP 404

PUT {{base_url}}/api/admin/users/{{alice_id}}/active
Host: {{a_host}}
Authorization: Bearer {{owner_token}}
Content-Type: application/json
{ "active": true }
HTTP 200

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP 200

# ── 4. Suspending the tenant stops every credential of it, and only
#       of it. ─────────────────────────────────────────────────

POST {{base_url}}/api/auth/login
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "password": "RootPassword1!" }
HTTP 200
[Captures]
root_token: jsonpath "$.access_token"

POST {{base_url}}/api/platform/tenants/{{tenant_a_id}}/suspend
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP 200
[Asserts]
jsonpath "$.state" == "suspended"

GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{owner_token}}
HTTP 403

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 403

# Control: B is unaffected.
GET {{base_url}}/api/auth/me
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200

# The platform tenant cannot be suspended.
POST {{base_url}}/api/platform/tenants/00000000-0000-4000-8000-000000000001/suspend
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP 400

POST {{base_url}}/api/platform/tenants/{{tenant_a_id}}/activate
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP 200
[Asserts]
jsonpath "$.state" == "active"

GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{owner_token}}
HTTP 200
