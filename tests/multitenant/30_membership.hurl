# =============================================================
# OxiCloud multi-tenant — a suspended membership revokes sessions
# =============================================================
# run.sh logs alice in (captured below), then sets her membership in
# tenant A to 'suspended' directly in the database (there is no REST
# surface for memberships in M1) and runs this file. The account
# itself stays active; only its membership in A is suspended.
#
# The flags cache is invalidated by REST writes, not by a direct
# database write, so the refusal can take up to the cache TTL (30 s):
# the request is retried until it answers 401.
# =============================================================

GET {{base_url}}/api/auth/me
Host: {{a_host}}
Authorization: Bearer {{alice_access}}
[Options]
retry: 40
retry-interval: 1000
HTTP 401

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP *
[Asserts]
status >= 400
status < 500

# Control: the tenant's owner is unaffected.
POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
