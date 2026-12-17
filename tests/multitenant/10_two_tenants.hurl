# =============================================================
# OxiCloud multi-tenant — two tenants on one server (M1 gate)
# =============================================================
# Runs against a server started by `tests/multitenant/run.sh`:
# OXICLOUD_MULTI_TENANT=true, a non-owner runtime role, a fresh
# database, and `platform.test` registered for the default tenant.
#
# Every request names its tenant by Host header. The scenario:
#   1. platform owner set up, two tenants created over the API;
#   2. each tenant uploads, lists, shares and downloads;
#   3. the same content in both tenants stays two blobs;
#   4. no credential, id, hostname or route crosses tenants;
#   5. surfaces that are not tenant-isolated are refused server-side.
# =============================================================


# ── 1. Platform bootstrap ─────────────────────────────────────

# An unregistered hostname gets nothing, not even the anonymous config.
GET {{base_url}}/api/config
Host: nobody.test
HTTP 421

POST {{base_url}}/api/setup
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "email": "root@platform.test", "password": "RootPassword1!" }
HTTP 201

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
{ "slug": "tenant-a", "display_name": "Tenant A", "hostnames": ["{{a_host}}"],
  "owner_username": "owner", "owner_email": "owner@a.test", "owner_password": "OwnerPasswordA1!" }
HTTP 201
[Captures]
tenant_a_id: jsonpath "$.tenant.id"
[Asserts]
jsonpath "$.tenant.hostnames[0]" == "{{a_host}}"
jsonpath "$.owner.role" == "owner"

# Same owner username in the second tenant: usernames are per tenant.
POST {{base_url}}/api/platform/tenants
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "slug": "tenant-b", "display_name": "Tenant B", "hostnames": ["{{b_host}}"],
  "owner_username": "owner", "owner_email": "owner@b.test", "owner_password": "OwnerPasswordB1!" }
HTTP 201
[Captures]
tenant_b_id: jsonpath "$.tenant.id"

# A hostname belongs to one tenant.
POST {{base_url}}/api/platform/tenants
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "slug": "tenant-c", "display_name": "Tenant C", "hostnames": ["{{a_host}}"],
  "owner_username": "owner", "owner_email": "owner@c.test", "owner_password": "OwnerPasswordC1!" }
HTTP 409


# ── 2. Each tenant: log in, upload, list, download ────────────

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"
a_refresh: jsonpath "$.refresh_token"
a_owner_id: jsonpath "$.user.full.user.id"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"
b_owner_id: jsonpath "$.user.full.user.id"

# A's password does not open B's account of the same name.
POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 403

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

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/same.txt; text/plain
HTTP 201
[Captures]
a_same_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/only-a.txt; text/plain
HTTP 201
[Captures]
a_only_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Host: {{b_host}}
Authorization: Bearer {{b_token}}
[MultipartFormData]
folder_id: {{b_home}}
file: file,fixtures/same.txt; text/plain
HTTP 201
[Captures]
b_same_id: jsonpath "$.id"

GET {{base_url}}/api/files?folder_id={{a_home}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$[*].name" contains "same.txt"
jsonpath "$[*].name" contains "only-a.txt"

# B lists its own home: one file, never A's.
GET {{base_url}}/api/files?folder_id={{b_home}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].name" == "same.txt"

GET {{base_url}}/api/files/{{a_same_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
body == "identical bytes uploaded by two tenants\n"

GET {{base_url}}/api/files/{{b_same_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
body == "identical bytes uploaded by two tenants\n"


# ── 3. Sharing inside a tenant; recipient lookup ──────────────

POST {{base_url}}/api/admin/users
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!", "email": "alice@a.test", "role": "user" }
HTTP 201
[Captures]
a_alice_id: jsonpath "$.user.id"

# The same username in B is a different account.
POST {{base_url}}/api/admin/users
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePasswordB1!", "email": "alice@b.test", "role": "user" }
HTTP 201
[Captures]
b_alice_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePassword1!" }
HTTP 200
[Captures]
a_alice_token: jsonpath "$.access_token"

# Recipient lookup in A lists A's people only.
GET {{base_url}}/api/address-books/system/contacts
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
body contains "{{a_alice_id}}"
body not contains "{{b_alice_id}}"
body not contains "{{b_owner_id}}"
body not contains "alice@b.test"

POST {{base_url}}/api/grants
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{a_alice_id}}" },
  "resource": { "type": "file", "id": "{{a_only_id}}" },
  "role": "viewer" }
HTTP 201

GET {{base_url}}/api/files/{{a_only_id}}
Host: {{a_host}}
Authorization: Bearer {{a_alice_token}}
HTTP 200
[Asserts]
body == "only tenant A has this\n"

# Sharing with another tenant's account is refused: the account does not
# exist from inside A.
POST {{base_url}}/api/grants
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{b_alice_id}}" },
  "resource": { "type": "file", "id": "{{a_only_id}}" },
  "role": "viewer" }
HTTP *
[Asserts]
status >= 400
status < 500

# Profile lookup of B's account from A: absent.
GET {{base_url}}/api/users/{{b_alice_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404


# ── 4. Nothing crosses tenants ────────────────────────────────

# Token of A presented on B's hostname.
GET {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{a_token}}
HTTP 401

# Platform owner's token on a tenant hostname.
GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{root_token}}
HTTP 401

# B's own session asking for A's file id.
GET {{base_url}}/api/files/{{a_only_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

GET {{base_url}}/api/folders/{{a_home}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

# Listing A's folder from B yields nothing of A's (404 or an empty list).
GET {{base_url}}/api/files?folder_id={{a_home}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP *
[Asserts]
body not contains "only-a.txt"
body not contains "{{a_same_id}}"

# B cannot grant itself onto A's file.
POST {{base_url}}/api/grants
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{b_alice_id}}" },
  "resource": { "type": "file", "id": "{{a_only_id}}" },
  "role": "viewer" }
HTTP *
[Asserts]
status >= 400
status < 500

# A's refresh token on B's hostname.
POST {{base_url}}/api/auth/refresh
Host: {{b_host}}
Content-Type: application/json
{ "refresh_token": "{{a_refresh}}" }
HTTP *
[Asserts]
status >= 400
status < 500

# (A's session COOKIE on B's hostname is checked by run.sh with curl:
# Hurl's cookie jar is keyed by the Host header, so it would send B's
# own cookie here instead.)

# A tenant owner is not a platform owner.
GET {{base_url}}/api/platform/tenants
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

GET {{base_url}}/api/admin/settings/oidc
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404


# ── 5. Surfaces that are off in multi-tenant mode ─────────────

# (WebDAV, the Nextcloud API and app passwords were in this list until M2
# phase E; 70_webdav_and_nextcloud.hurl pins what they do now. Search was
# until M3 phase A; 80_search.hurl pins it.)

PROPFIND {{base_url}}/caldav/
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

PROPFIND {{base_url}}/carddav/
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

PROPFIND {{base_url}}/remote.php/dav/calendars/owner/
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

GET {{base_url}}/.well-known/caldav
Host: {{a_host}}
HTTP 404

# Search is served now (M3 phase A), and is read only.
POST {{base_url}}/api/search
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

GET {{base_url}}/api/batch/download?file_ids={{a_only_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

# Public links (M2 phase C): the door is routed in multi-tenant mode now,
# and still opens nothing here, because a tenant has no public links
# until its administrator enables them. 50_links_and_drops.hurl pins the
# rest (isolation between tenants once they are on).
GET {{base_url}}/api/s/anything
Host: {{a_host}}
HTTP 404

GET {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == false
jsonpath "$.drops_enabled" == false

POST {{base_url}}/api/shares
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "item_id": "{{a_only_id}}", "item_type": "file" }
HTTP 405

POST {{base_url}}/api/auth/register
Host: {{a_host}}
Content-Type: application/json
{ "username": "mallory", "password": "MalloryPassword1!", "email": "m@example.com" }
HTTP 404

# Basic auth is for app passwords only: the account's own password is not
# one.
GET {{base_url}}/api/folders
Host: {{a_host}}
[BasicAuth]
owner: OwnerPasswordA1!
HTTP 401
