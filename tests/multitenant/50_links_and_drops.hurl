# =============================================================
# OxiCloud multi-tenant — public links and upload-only drops
# (M2 phase C)
# =============================================================
# Runs after 40_tenant_quota_and_departure.hurl, with `l_host` set by
# run.sh. docs/architecture/public-links-and-drops.md. The scenario pins:
#   1. a tenant has no public links until its administrator enables
#      them: creating one is refused and no token opens;
#   2. a link opens only on its tenant's hostname. On another tenant's
#      hostname (and on the platform's) it is a 404, exactly as an
#      unknown token is, on every door: landing, verify, upload;
#   3. a visitor session (the share ring) minted on one tenant's
#      hostname is not a credential on another's;
#   4. the link policy is each tenant's own;
#   5. an upload-only link works on its tenant's hostname, gives no
#      session, and what arrives is the tenant's (run.sh checks the
#      rows and the blob namespace);
#   6. a drop counts against the tenant's quota (507);
#   7. switching links off closes existing links and open sessions;
#   8. what was off for visitors in M1 is still off.
# run.sh checks the database rows, the blob files and the audit lines
# in the server log after this file.
#
# Every request names its tenant by Host header, and Hurl's cookie jar
# follows that header: a cookie set on one hostname is sent back only
# to that hostname, as in a browser. So each login below is followed by
# a throwaway login and logout on the same hostname, which leaves the
# jar without a session cookie there (and the first token valid), and
# the cross-hostname ring check (3) presents the cookie explicitly.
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
{ "slug": "tenant-l", "display_name": "Tenant L", "hostnames": ["{{l_host}}"],
  "owner_username": "owner", "owner_email": "owner@l.test", "owner_password": "OwnerPasswordL1!" }
HTTP 201
[Captures]
tenant_l_id: jsonpath "$.tenant.id"

PUT {{base_url}}/api/platform/tenants/{{tenant_l_id}}/quota
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "quota_bytes": 100 }
HTTP 200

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

POST {{base_url}}/api/auth/login
Host: {{l_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordL1!" }
HTTP 200
[Captures]
l_token: jsonpath "$.access_token"

# Throwaway sessions, logged out at once (see the header).
POST {{base_url}}/api/auth/login
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "password": "RootPassword1!" }
HTTP 200
[Captures]
throwaway_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/logout
Host: {{platform_host}}
Authorization: Bearer {{throwaway_token}}
HTTP 200

# CANARY: requests to this hostname without a Bearer token are anonymous.
GET {{base_url}}/api/auth/me
Host: {{platform_host}}
HTTP 401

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

# CANARY: requests to this hostname without a Bearer token are anonymous.
GET {{base_url}}/api/auth/me
Host: {{a_host}}
HTTP 401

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

# CANARY: requests to this hostname without a Bearer token are anonymous.
GET {{base_url}}/api/auth/me
Host: {{b_host}}
HTTP 401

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

# CANARY: requests to this hostname without a Bearer token are anonymous.
GET {{base_url}}/api/auth/me
Host: {{l_host}}
HTTP 401


# ── 1. Off until the tenant's administrator says otherwise ───

GET {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == false
jsonpath "$.drops_enabled" == false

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
{ "name": "links", "parent_id": "{{a_home}}" }
HTTP 201
[Captures]
a_folder: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_folder}}
file: file,fixtures/only-a.txt; text/plain
HTTP 201
[Captures]
a_file: jsonpath "$.id"

POST {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "name": "inbox", "parent_id": "{{a_home}}" }
HTTP 201
[Captures]
a_inbox: jsonpath "$.id"

# Refused: audit share.rejected / tenant_links_disabled.
POST {{base_url}}/api/shares
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "item_id": "{{a_folder}}", "item_type": "folder" }
HTTP 405

# The M1 pin, restated: with links off, no token opens on any door.
GET {{base_url}}/api/s/anything
Host: {{a_host}}
HTTP 404

POST {{base_url}}/api/s/anything/verify
Host: {{a_host}}
Content-Type: application/json
{ "password": "x" }
HTTP 404

POST {{base_url}}/api/s/anything/upload
Host: {{a_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 404

# The platform operator is not a tenant administrator of A: the policy
# is set on A's hostname by A's admin, and the platform hostname's
# policy is the platform tenant's own.
PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{root_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false }
HTTP 401

PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false }
HTTP 401

PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false }
HTTP 200


# ── 4. The policy is each tenant's own ───────────────────────
GET {{base_url}}/api/admin/tenant/link-policy
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == false

GET {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == true
jsonpath "$.drops_enabled" == true


# ── 2. A link opens only on its tenant's hostname ────────────
POST {{base_url}}/api/shares
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "item_id": "{{a_folder}}", "item_type": "folder" }
HTTP 201
[Captures]
a_link_id: jsonpath "$.id"
a_link: jsonpath "$.token"
[Asserts]
# The URL handed out is on the tenant's own hostname.
jsonpath "$.url" == "http://{{a_host}}/s/{{a_link}}"

POST {{base_url}}/api/shares
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "item_id": "{{a_folder}}", "item_type": "folder", "password": "link-password-A1!" }
HTTP 201
[Captures]
a_pw_link: jsonpath "$.token"

POST {{base_url}}/api/shares
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "item_id": "{{a_inbox}}", "item_type": "folder", "permission": "upload_only", "max_file_bytes": 1000 }
HTTP 201
[Captures]
a_drop_id: jsonpath "$.id"
a_drop: jsonpath "$.token"

# B's owner cannot see or manage A's link by id.
GET {{base_url}}/api/shares/{{a_link_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

DELETE {{base_url}}/api/shares/{{a_link_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

# On B's hostname and on the platform's: 404 on every door, the same
# status and error type as a token nobody issued (the message echoes the
# token that was asked for, nothing else). Audit: share.access_rejected /
# token_of_other_tenant, against unknown_token for the control.
GET {{base_url}}/api/s/{{a_link}}
Host: {{b_host}}
HTTP 404
[Asserts]
jsonpath "$.error_type" == "NotFound"
cookie "oxi_shares" not exists

GET {{base_url}}/api/s/00000000-0000-4000-8000-00000000dead
Host: {{b_host}}
HTTP 404
[Asserts]
jsonpath "$.error_type" == "NotFound"

GET {{base_url}}/api/s/{{a_link}}
Host: {{platform_host}}
HTTP 404

POST {{base_url}}/api/s/{{a_pw_link}}/verify
Host: {{b_host}}
Content-Type: application/json
{ "password": "link-password-A1!" }
HTTP 404
[Asserts]
header "Set-Cookie" not exists

POST {{base_url}}/api/s/{{a_drop}}/upload
Host: {{b_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 404
[Captures]
foreign_drop_body: body

POST {{base_url}}/api/s/00000000-0000-4000-8000-00000000dead/upload
Host: {{b_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 404
[Asserts]
body == {{foreign_drop_body}}

POST {{base_url}}/api/s/{{a_drop}}/upload
Host: {{platform_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 404

# B having links enabled changes none of that: the token is not B's.
PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false }
HTTP 200

GET {{base_url}}/api/s/{{a_link}}
Host: {{b_host}}
HTTP 404

POST {{base_url}}/api/s/{{a_drop}}/upload
Host: {{b_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 404

# Control: on A's hostname the same tokens work.
GET {{base_url}}/api/s/{{a_pw_link}}
Host: {{a_host}}
HTTP 401
[Asserts]
jsonpath "$.requiresPassword" == true

GET {{base_url}}/api/s/{{a_link}}
Host: {{a_host}}
HTTP 200
[Asserts]
jsonpath "$.url" == "http://{{a_host}}/s/{{a_link}}"
cookie "oxi_shares" exists
[Captures]
a_ring: cookie "oxi_shares"

GET {{base_url}}/api/files/{{a_file}}
Host: {{a_host}}
HTTP 200
[Asserts]
body == "only tenant A has this\n"


# ── 3. The visitor session does not cross hostnames ──────────
# A's ring, carried by hand to B's hostname and the platform's (a
# browser would not send it there; an attacker would). It is not a
# credential there (audit: tenancy.cross_tenant_rejected /
# ring_of_other_tenant), with B's links on.
GET {{base_url}}/api/files/{{a_file}}
Host: {{b_host}}
Cookie: oxi_shares={{a_ring}}
HTTP 401

GET {{base_url}}/api/folders/{{a_folder}}/resources
Host: {{b_host}}
Cookie: oxi_shares={{a_ring}}
HTTP 401

GET {{base_url}}/api/files/{{a_file}}
Host: {{platform_host}}
Cookie: oxi_shares={{a_ring}}
HTTP 401

# Control: the same cookie, by hand, on A's hostname.
GET {{base_url}}/api/files/{{a_file}}
Host: {{a_host}}
Cookie: oxi_shares={{a_ring}}
HTTP 200

# ── 8. Still off for a visitor, as in M1 ─────────────────────
GET {{base_url}}/api/batch/download?file_ids={{a_file}}
Host: {{a_host}}
HTTP 404

# Search is served in multi-tenant mode since M3 phase A, but not to a
# link visitor (this file's cookie jar holds A's share ring): refused by
# the visitor gate, as on a single-tenant server, instead of the tenant
# layer's 404.
GET {{base_url}}/api/search?query=only
Host: {{a_host}}
HTTP 403
[Asserts]
body not contains "only-a.txt"


# ── 5. The drop, on its own hostname ─────────────────────────
POST {{base_url}}/api/s/{{a_drop}}/upload
Host: {{a_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 201
[Asserts]
jsonpath "$.received" == true
jsonpath "$.size" == 30
jsonpath "$.id" not exists
jsonpath "$.name" not exists

# The ring in the jar (A's read link) opens the read link's folder and
# nothing in the drop's: a drop gives its visitor no grant.
GET {{base_url}}/api/files?folder_id={{a_inbox}}
Host: {{a_host}}
HTTP 403

GET {{base_url}}/api/files?folder_id={{a_inbox}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].name" == "drop-a.txt"

GET {{base_url}}/api/shares/{{a_drop_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.upload.files_received" == 1
jsonpath "$.upload.bytes_received" == 30


# ── 6. A drop counts against the tenant's quota ──────────────
# Tenant L holds 100 bytes. Its drop takes a 60-byte file and refuses
# the next (audit: tenancy.quota_exceeded, then share.drop_rejected /
# quota_exceeded). The answer is the link's "no room", not a quota report.
PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{l_host}}
Authorization: Bearer {{l_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false }
HTTP 200

GET {{base_url}}/api/folders
Host: {{l_host}}
Authorization: Bearer {{l_token}}
HTTP 200
[Captures]
l_home: jsonpath "$[0].id"

POST {{base_url}}/api/shares
Host: {{l_host}}
Authorization: Bearer {{l_token}}
Content-Type: application/json
{ "item_id": "{{l_home}}", "item_type": "folder", "permission": "upload_only" }
HTTP 201
[Captures]
l_drop_id: jsonpath "$.id"
l_drop: jsonpath "$.token"

POST {{base_url}}/api/s/{{l_drop}}/upload
Host: {{l_host}}
[MultipartFormData]
file: file,fixtures/quota-1.txt; text/plain
HTTP 201

POST {{base_url}}/api/s/{{l_drop}}/upload
Host: {{l_host}}
[MultipartFormData]
file: file,fixtures/quota-2.txt; text/plain
HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"

# The refused file left no trace: one file, and the link's counters
# show one (the reservation was handed back).
GET {{base_url}}/api/files?folder_id={{l_home}}
Host: {{l_host}}
Authorization: Bearer {{l_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 1

GET {{base_url}}/api/shares/{{l_drop_id}}
Host: {{l_host}}
Authorization: Bearer {{l_token}}
HTTP 200
[Asserts]
jsonpath "$.upload.files_received" == 1
jsonpath "$.upload.bytes_received" == 60

GET {{base_url}}/api/admin/tenant/storage
Host: {{l_host}}
Authorization: Bearer {{l_token}}
HTTP 200
[Asserts]
jsonpath "$.current_bytes" == 60


# ── 7. Links off closes what is open ─────────────────────────
PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "links_enabled": false, "drops_enabled": false, "require_password": false }
HTTP 200

# The ring in the jar was good a moment ago.
GET {{base_url}}/api/files/{{a_file}}
Host: {{a_host}}
HTTP 401

GET {{base_url}}/api/s/{{a_link}}
Host: {{a_host}}
HTTP 404

POST {{base_url}}/api/s/{{a_drop}}/upload
Host: {{a_host}}
[MultipartFormData]
file: file,fixtures/drop-a.txt; text/plain
HTTP 404

# A's switch did not close L's link.
GET {{base_url}}/api/s/{{l_drop}}
Host: {{l_host}}
HTTP 200
[Asserts]
jsonpath "$.permission" == "upload_only"

# Left as found for whatever runs next: A and B have links off again.
PUT {{base_url}}/api/admin/tenant/link-policy
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "links_enabled": false, "drops_enabled": false, "require_password": false }
HTTP 200
