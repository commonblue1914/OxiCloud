# =============================================================
# OxiCloud — public-link controls, tenant link policy, upload-only drops
# =============================================================
# docs/architecture/public-links-and-drops.md (multi-tenant fork, M2
# phase C). On a single-tenant install the default tenant's policy is
# "everything allowed", so this file sets the policy it needs and puts
# the default back before it ends.
#
# Pins, each with the refusal AND an allowed caller succeeding:
#   A. GET/PUT /api/admin/tenant/link-policy: admins only, validated.
#   B. Creating links: the permission enum, which limits go with which
#      kind, who may create a drop.
#   C. An upload-only link as an anonymous visitor: upload works; no
#      session, no listing, no read, no overwrite, no delete; the
#      receipt names nothing; a taken name is renamed with the same
#      answer; per-file cap (413), total cap and file-count cap (507);
#      a read link's token and an unknown token are the same 404.
#   D. The owner sees what arrived, under which link.
#   E. Password, password change (revokes the unlock cookie at once),
#      expiry (410), revocation (404) on a drop.
#   F. Password change revokes a READ link's unlock cookie too.
#   G. Tenant policy: password required, expiry cap, drops off, links
#      off (closes existing links and open visitor sessions, keeps the
#      rows), back on. A drop counts against its creator's quota (507).
#   H. Rate limit on the anonymous upload door (429).
#   I. Owner departure: links on a handed-over drive keep working.
#
# Audit reasons behind the refusals (asserted from the server log in
# tests/multitenant/run.sh, where the log is the scenario's own):
#   share.rejected            tenant_links_disabled, tenant_drops_disabled
#   share.access_rejected     unknown_token, tenant_links_disabled,
#                             tenant_drops_disabled, bad_password
#   share.drop_rejected       not_a_drop, expired, password_required,
#                             file_too_large, link_full, creator_inactive,
#                             rate_limited
#   drive.public_link_refused password_required, expiry_over_cap
#
# Hurl keeps ONE cookie jar per file and a login sets a session cookie,
# so "anonymous" sections start with POST /api/auth/logout and a canary
# (see anonymous_share_session.hurl). Authenticated requests always
# carry their Bearer token.
#
# Fixtures: hello.txt and hello-copy.txt are 32 bytes, hello-trashed.txt
# is 35, content-canary.txt is 329.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
HTTP 200
[Captures]
home_id: jsonpath "$[0].id"

POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lc-inbox", "parent_id": "{{home_id}}" }
HTTP 201
[Captures]
inbox_id: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "name": "lc-docs", "parent_id": "{{home_id}}" }
HTTP 201
[Captures]
docs_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Authorization: Bearer {{admin_token}}
[MultipartFormData]
folder_id: {{docs_id}}
file: file,fixtures/hello.txt; text/plain
HTTP 201
[Captures]
doc_file_id: jsonpath "$.id"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "lc-bob", "password": "LcBobPassword1!", "email": "lc-bob@example.com", "role": "user" }
HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lc-bob", "password": "LcBobPassword1!" }
HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


# ── A. The tenant link policy endpoint ───────────────────────
# Single-tenant default: everything allowed, nothing required.
GET {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == true
jsonpath "$.drops_enabled" == true
jsonpath "$.require_password" == false
jsonpath "$.max_expiry_days" == null

# Not an administrator: refused, read and write alike.
GET {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{bob_token}}
HTTP 403

PUT {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{bob_token}}
Content-Type: application/json
{ "links_enabled": false, "drops_enabled": false, "require_password": false }
HTTP 403

# ...and bob's attempt changed nothing.
GET {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == true

PUT {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false, "max_expiry_days": 0 }
HTTP 400

# Closed body: a misspelt field is not read as "no rule".
PUT {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false, "max_days": 7 }
HTTP 422


# ── B. Creating links ────────────────────────────────────────
# The permission is an enum of two. "write" is not one of them.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "write" }
HTTP 400

# A drop is a folder link.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{doc_file_id}}", "item_type": "file", "permission": "upload_only" }
HTTP 400

# Each kind takes only its own limits.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only", "max_downloads": 3 }
HTTP 400

POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder", "max_file_bytes": 10 }
HTTP 400

POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only", "max_files": 0 }
HTTP 400

# bob has no right to admin's folder: 404, as for any link.
POST {{base_url}}/api/shares
Authorization: Bearer {{bob_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only" }
HTTP 404

# The drop: 40 bytes a file, 100 bytes and 4 files in all.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only",
  "max_file_bytes": 40, "max_total_bytes": 100, "max_files": 4 }
HTTP 201
[Captures]
drop_id: jsonpath "$.id"
drop_token: jsonpath "$.token"
[Asserts]
jsonpath "$.permission" == "upload_only"
jsonpath "$.upload.max_file_bytes" == 40
jsonpath "$.upload.max_total_bytes" == 100
jsonpath "$.upload.max_files" == 4
jsonpath "$.upload.bytes_received" == 0
jsonpath "$.upload.files_received" == 0

# A drop created with no limits gets the server's per-file cap.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only" }
HTTP 201
[Captures]
default_drop_id: jsonpath "$.id"
[Asserts]
jsonpath "$.upload.max_file_bytes" == 104857600
jsonpath "$.upload.max_total_bytes" == null
jsonpath "$.upload.max_files" == null

DELETE {{base_url}}/api/shares/{{default_drop_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

# A read link, the kind every link was before: permission "read".
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder" }
HTTP 201
[Captures]
read_id: jsonpath "$.id"
read_token: jsonpath "$.token"
[Asserts]
jsonpath "$.permission" == "read"
jsonpath "$.upload" not exists


# ── C. The drop, as an anonymous visitor ─────────────────────
POST {{base_url}}/api/auth/logout
Authorization: Bearer {{bob_token}}
HTTP 200

# CANARY: no session and no ring in the jar.
GET {{base_url}}/api/auth/me
HTTP 401

# The landing says what the link is and what it accepts, not what it
# has received, and hands out NO visitor session.
GET {{base_url}}/api/s/{{drop_token}}
HTTP 200
[Asserts]
jsonpath "$.permission" == "upload_only"
jsonpath "$.upload.max_file_bytes" == 40
jsonpath "$.upload.bytes_received" not exists
jsonpath "$.upload.files_received" not exists
cookie "oxi_shares" not exists

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201
[Asserts]
jsonpath "$.received" == true
jsonpath "$.size" == 32
jsonpath "$.id" not exists
jsonpath "$.name" not exists
jsonpath "$.path" not exists

# The same name again: stored beside the first (never over it), and the
# answer is the same shape, so it is not a test for what the folder holds.
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201
[Asserts]
jsonpath "$.received" == true
jsonpath "$.size" == 32
jsonpath "$.name" not exists

# Still no session: the folder, its files and the file just sent are
# all out of reach.
GET {{base_url}}/api/auth/me
HTTP 401

GET {{base_url}}/api/files?folder_id={{inbox_id}}
HTTP 401

GET {{base_url}}/api/folders/{{inbox_id}}/resources
HTTP 401

GET {{base_url}}/api/folders/{{inbox_id}}
HTTP 401

# The upload door has one verb.
GET {{base_url}}/api/s/{{drop_token}}/upload
HTTP 405

DELETE {{base_url}}/api/s/{{drop_token}}/upload
HTTP 405

PUT {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 405

# No file part.
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
note: nothing here
HTTP 400

# Per-file cap: 329 bytes into a 40-byte link.
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/content-canary.txt; text/plain
HTTP 413
[Asserts]
jsonpath "$.error_type" == "PayloadTooLarge"

# 64 + 35 = 99 of 100.
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-trashed.txt; text/plain
HTTP 201
[Asserts]
jsonpath "$.size" == 35

# Total cap: 1 byte left, 32 offered. No room (not "too large": the file
# fits the per-file cap).
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-copy.txt; text/plain
HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"

# A read link's token is not an upload capability, and says so exactly
# as a token nobody ever issued does.
POST {{base_url}}/api/s/{{read_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 404
[Captures]
not_a_drop_body: body

POST {{base_url}}/api/s/00000000-0000-4000-8000-00000000dead/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 404
[Asserts]
body == {{not_a_drop_body}}


# ── D. The owner's view ──────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

# Three files arrived; the refused ones left nothing behind, and the
# first hello.txt was not overwritten by the second.
GET {{base_url}}/api/files?folder_id={{inbox_id}}
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 3
jsonpath "$[*].name" contains "hello.txt"
jsonpath "$[*].name" contains "hello-trashed.txt"
jsonpath "$[*].name" not contains "hello-copy.txt"
jsonpath "$[*].name" not contains "content-canary.txt"

GET {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.upload.files_received" == 3
jsonpath "$.upload.bytes_received" == 99

# Lift the total cap; the file-count cap (4) is what is left.
PUT {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "max_total_bytes": null }
HTTP 200
[Asserts]
jsonpath "$.upload.max_total_bytes" == null
jsonpath "$.upload.max_files" == 4
jsonpath "$.upload.max_file_bytes" == 40

# A drop has no download limit to set.
PUT {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "max_downloads": 5 }
HTTP 400

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

GET {{base_url}}/api/auth/me
HTTP 401

# Fourth file: accepted.
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-copy.txt; text/plain
HTTP 201

# Fifth: the file-count cap. Refused before a byte is read.
POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-copy.txt; text/plain
HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


# ── E. Password, expiry and revocation on the drop ───────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "password": "drop-password-one-1!", "max_files": null }
HTTP 200
[Asserts]
jsonpath "$.has_password" == true
jsonpath "$.upload.max_files" == null

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

GET {{base_url}}/api/auth/me
HTTP 401

GET {{base_url}}/api/s/{{drop_token}}
HTTP 401
[Asserts]
jsonpath "$.requiresPassword" == true

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 401
[Asserts]
jsonpath "$.requiresPassword" == true

POST {{base_url}}/api/s/{{drop_token}}/verify
Content-Type: application/json
{ "password": "not-the-password" }
HTTP 401

# The right password unlocks the upload, and still gives no session.
POST {{base_url}}/api/s/{{drop_token}}/verify
Content-Type: application/json
{ "password": "drop-password-one-1!" }
HTTP 200
[Asserts]
header "Set-Cookie" exists
cookie "oxi_shares" not exists
jsonpath "$.permission" == "upload_only"

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201

GET {{base_url}}/api/files?folder_id={{inbox_id}}
HTTP 401

# The owner changes the password: the visitor's unlock stops working at
# once, without waiting for the cookie to expire.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "password": "drop-password-two-2!" }
HTTP 200

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 401

POST {{base_url}}/api/s/{{drop_token}}/verify
Content-Type: application/json
{ "password": "drop-password-two-2!" }
HTTP 200

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201

# Expiry: the link is gone for the visitor who was unlocked a moment ago.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "expires_at": 1000000000 }
HTTP 200

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 410

GET {{base_url}}/api/s/{{drop_token}}
HTTP 410

# Not expired again, then revoked: 404, the same as a token that never was.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "expires_at": 33000000000 }
HTTP 200

DELETE {{base_url}}/api/shares/{{drop_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

# Revoking the link did not take the received files with it.
GET {{base_url}}/api/files?folder_id={{inbox_id}}
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 6

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

POST {{base_url}}/api/s/{{drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 404
[Asserts]
body == {{not_a_drop_body}}


# ── F. A read link's password change revokes its unlock too ──
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder", "password": "read-password-one-1!" }
HTTP 201
[Captures]
pw_read_id: jsonpath "$.id"
pw_read_token: jsonpath "$.token"

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

POST {{base_url}}/api/s/{{pw_read_token}}/verify
Content-Type: application/json
{ "password": "read-password-one-1!" }
HTTP 200

GET {{base_url}}/api/s/{{pw_read_token}}
HTTP 200

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/shares/{{pw_read_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "password": "read-password-two-2!" }
HTTP 200

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

# The cookie from the old password no longer opens the landing.
GET {{base_url}}/api/s/{{pw_read_token}}
HTTP 401
[Asserts]
jsonpath "$.requiresPassword" == true


# ── G. Tenant policy ─────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

DELETE {{base_url}}/api/shares/{{pw_read_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

# A second drop, to watch the policy act on a link that already exists.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only" }
HTTP 201
[Captures]
drop2_id: jsonpath "$.id"
drop2_token: jsonpath "$.token"

# G1. Password required, 7 days at most, drops off.
PUT {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": false, "require_password": true, "max_expiry_days": 7 }
HTTP 200
[Asserts]
jsonpath "$.require_password" == true
jsonpath "$.max_expiry_days" == 7

# No password: refused.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder", "expires_at": 1000000000 }
HTTP 405

# A password but no expiry: over the cap (never is the longest there is).
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder", "password": "policy-password-1!" }
HTTP 405

# A password and an expiry far beyond 7 days: refused.
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder", "password": "policy-password-1!", "expires_at": 33000000000 }
HTTP 405

# Allowed: a password and an expiry inside the cap (already past, which
# is as far inside as it gets and needs no clock arithmetic here).
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder", "password": "policy-password-1!", "expires_at": 1000000000 }
HTTP 201
[Captures]
policy_link_id: jsonpath "$.id"

# The rule cannot be edited away afterwards: removing the password or
# stretching the expiry is refused like creating without them.
PUT {{base_url}}/api/shares/{{policy_link_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "password": "" }
HTTP 405

PUT {{base_url}}/api/shares/{{policy_link_id}}
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "expires_at": 33000000000 }
HTTP 405

DELETE {{base_url}}/api/shares/{{policy_link_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

# Drops are off: none can be made...
POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{inbox_id}}", "item_type": "folder", "permission": "upload_only", "password": "policy-password-1!", "expires_at": 1000000000 }
HTTP 405

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

# ...and the one that exists is closed, on every door, as an unknown token.
POST {{base_url}}/api/s/{{drop2_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 404
[Asserts]
body == {{not_a_drop_body}}

GET {{base_url}}/api/s/{{drop2_token}}
HTTP 404

# The read link made before the policy is untouched by "password
# required" (the rule binds new and changed links) and opens a session.
GET {{base_url}}/api/s/{{read_token}}
HTTP 200
[Asserts]
cookie "oxi_shares" exists

GET {{base_url}}/api/files/{{doc_file_id}}
HTTP 200

# G2. Links off: the open session closes with them.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "links_enabled": false, "drops_enabled": true, "require_password": false }
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == false
jsonpath "$.max_expiry_days" == null

POST {{base_url}}/api/shares
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "item_id": "{{docs_id}}", "item_type": "folder" }
HTTP 405

# The owner still sees and manages the link that exists.
GET {{base_url}}/api/shares/{{read_id}}
Authorization: Bearer {{admin_token}}
HTTP 200

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

# The visitor's ring is in the jar and is no longer a credential.
GET {{base_url}}/api/files/{{doc_file_id}}
HTTP 401

GET {{base_url}}/api/s/{{read_token}}
HTTP 404

POST {{base_url}}/api/s/{{read_token}}/verify
Content-Type: application/json
{ "password": "anything" }
HTTP 404

# drops_enabled is true, and means nothing while links are off.
POST {{base_url}}/api/s/{{drop2_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 404

# G3. Back to the default: the same links work again. Nothing was deleted.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "links_enabled": true, "drops_enabled": true, "require_password": false, "max_expiry_days": null }
HTTP 200

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200

GET {{base_url}}/api/s/{{read_token}}
HTTP 200

GET {{base_url}}/api/files/{{doc_file_id}}
HTTP 200

POST {{base_url}}/api/s/{{drop2_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201


# ── G4. A drop counts against the creator's quota ────────────
# bob may hold 40 bytes. His drop takes one 32-byte file and refuses
# the next with the link's "no room": the same gate as his own uploads
# (StorageUsageService::check_upload_quotas_by_folder: user envelope,
# drive cap, tenant quota), and nothing is left behind by the refusal.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

PUT {{base_url}}/api/admin/users/{{bob_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 40 }
HTTP 200

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lc-bob", "password": "LcBobPassword1!" }
HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Authorization: Bearer {{bob_token}}
HTTP 200
[Captures]
bob_home: jsonpath "$[0].id"

POST {{base_url}}/api/shares
Authorization: Bearer {{bob_token}}
Content-Type: application/json
{ "item_id": "{{bob_home}}", "item_type": "folder", "permission": "upload_only" }
HTTP 201
[Captures]
bob_drop_id: jsonpath "$.id"
bob_drop_token: jsonpath "$.token"

POST {{base_url}}/api/s/{{bob_drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201

POST {{base_url}}/api/s/{{bob_drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-copy.txt; text/plain
HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"

GET {{base_url}}/api/files?folder_id={{bob_home}}
Authorization: Bearer {{bob_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 1

# The refused upload gave its reservation back.
GET {{base_url}}/api/shares/{{bob_drop_id}}
Authorization: Bearer {{bob_token}}
HTTP 200
[Asserts]
jsonpath "$.upload.files_received" == 1
jsonpath "$.upload.bytes_received" == 32

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{bob_token}}
HTTP 200


# ── H. Rate limit on the upload door ─────────────────────────
# The budget is per client address AND link (30 a minute by default),
# counted before the token is even looked up. A token of its own keeps
# this from spending any other entry's budget.
POST {{base_url}}/api/s/00000000-0000-4000-8000-0000000ra7e1/upload
[Options]
repeat: 30
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 404

POST {{base_url}}/api/s/00000000-0000-4000-8000-0000000ra7e1/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 429
[Asserts]
header "Retry-After" exists

# Another link's budget is untouched.
POST {{base_url}}/api/s/{{drop2_token}}/upload
[MultipartFormData]
file: file,fixtures/hello.txt; text/plain
HTTP 201


# ── I. Owner departure ───────────────────────────────────────
# dana makes a read link and a drop in her own drive and leaves. While
# she is only deactivated, the read link keeps working (its grant does
# not depend on her) and the drop is closed (it writes on her authority,
# and a deactivated account has none). Once her drive is handed to sam,
# both work: the links are sam's now.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "lc-dana", "password": "LcDanaPassword1!", "email": "lc-dana@example.com", "role": "user" }
HTTP 201
[Captures]
dana_id: jsonpath "$.user.id"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "lc-sam", "password": "LcSamPassword1!", "email": "lc-sam@example.com", "role": "user" }
HTTP 201
[Captures]
sam_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lc-dana", "password": "LcDanaPassword1!" }
HTTP 200
[Captures]
dana_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Authorization: Bearer {{dana_token}}
HTTP 200
[Captures]
dana_home: jsonpath "$[0].id"

POST {{base_url}}/api/folders
Authorization: Bearer {{dana_token}}
Content-Type: application/json
{ "name": "dana-inbox", "parent_id": "{{dana_home}}" }
HTTP 201
[Captures]
dana_inbox: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Authorization: Bearer {{dana_token}}
[MultipartFormData]
folder_id: {{dana_inbox}}
file: file,fixtures/hello.txt; text/plain
HTTP 201
[Captures]
dana_file: jsonpath "$.id"

POST {{base_url}}/api/shares
Authorization: Bearer {{dana_token}}
Content-Type: application/json
{ "item_id": "{{dana_inbox}}", "item_type": "folder" }
HTTP 201
[Captures]
dana_read_token: jsonpath "$.token"

POST {{base_url}}/api/shares
Authorization: Bearer {{dana_token}}
Content-Type: application/json
{ "item_id": "{{dana_inbox}}", "item_type": "folder", "permission": "upload_only" }
HTTP 201
[Captures]
dana_drop_id: jsonpath "$.id"
dana_drop_token: jsonpath "$.token"

PUT {{base_url}}/api/admin/users/{{dana_id}}/active
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "active": false, "successor_id": "{{sam_id}}" }
HTTP 200

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP *

GET {{base_url}}/api/s/{{dana_read_token}}
HTTP 200

GET {{base_url}}/api/files/{{dana_file}}
HTTP 200

POST {{base_url}}/api/s/{{dana_drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-copy.txt; text/plain
HTTP 404

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users/{{dana_id}}/handover
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "successor_id": "{{sam_id}}" }
HTTP 200

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lc-sam", "password": "LcSamPassword1!" }
HTTP 200
[Captures]
sam_token: jsonpath "$.access_token"

# The drop is sam's to manage now.
GET {{base_url}}/api/shares/{{dana_drop_id}}
Authorization: Bearer {{sam_token}}
HTTP 200
[Asserts]
jsonpath "$.created_by" == "{{sam_id}}"
jsonpath "$.permission" == "upload_only"

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{sam_token}}
HTTP 200

GET {{base_url}}/api/s/{{dana_read_token}}
HTTP 200

GET {{base_url}}/api/files/{{dana_file}}
HTTP 200

POST {{base_url}}/api/s/{{dana_drop_token}}/upload
[MultipartFormData]
file: file,fixtures/hello-copy.txt; text/plain
HTTP 201
[Asserts]
jsonpath "$.received" == true

# What arrived is in the handed-over folder, and counts as sam's.
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "lc-sam", "password": "LcSamPassword1!" }
HTTP 200
[Captures]
sam_token: jsonpath "$.access_token"

GET {{base_url}}/api/files?folder_id={{dana_inbox}}
Authorization: Bearer {{sam_token}}
HTTP 200
[Asserts]
jsonpath "$" count == 2
jsonpath "$[*].name" contains "hello-copy.txt"

GET {{base_url}}/api/shares/{{dana_drop_id}}
Authorization: Bearer {{sam_token}}
HTTP 200
[Asserts]
jsonpath "$.upload.files_received" == 1
jsonpath "$.upload.bytes_received" == 32


# ── Cleanup ──────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

GET {{base_url}}/api/admin/tenant/link-policy
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.links_enabled" == true
jsonpath "$.drops_enabled" == true
jsonpath "$.require_password" == false
jsonpath "$.max_expiry_days" == null

DELETE {{base_url}}/api/shares/{{read_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

DELETE {{base_url}}/api/shares/{{drop2_id}}
Authorization: Bearer {{admin_token}}
HTTP 204

DELETE {{base_url}}/api/folders/{{inbox_id}}
Authorization: Bearer {{admin_token}}
HTTP *

DELETE {{base_url}}/api/folders/{{docs_id}}
Authorization: Bearer {{admin_token}}
HTTP *

POST {{base_url}}/api/auth/logout
Authorization: Bearer {{admin_token}}
HTTP 200
