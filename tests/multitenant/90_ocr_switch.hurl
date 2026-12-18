# =============================================================
# OxiNimbus multi-tenant — OCR switch and first scans (M3 phase B)
# =============================================================
# run.sh restarted the server with `OXICLOUD_CONTENT_EXTRACTOR=tika`
# pointing at `fake-tika`, which logs every file sent to it. The server
# has OCR; each organization decides whether its files use it, and in
# multi-tenant mode that is off until its administrator turns it on.
#
# A turns OCR on, B leaves it off. Both then store a picture of text
# (byte-identical in both tenants: `ocr-twin.png`), and A one more.
# run.sh then checks that only A's two pictures reached Tika.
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

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "alice", "password": "AlicePasswordB1!" }
HTTP 200
[Captures]
b_alice_token: jsonpath "$.access_token"


# ── 1. Off by default, in every organization ──────────────────

GET {{base_url}}/api/admin/tenant/ocr
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == false
jsonpath "$.available" == true

GET {{base_url}}/api/admin/tenant/ocr
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == false
jsonpath "$.available" == true

# A regular member cannot read or flip it (the /api/admin nest's gate).
PUT {{base_url}}/api/admin/tenant/ocr
Host: {{b_host}}
Authorization: Bearer {{b_alice_token}}
Content-Type: application/json
{ "enabled": true }
HTTP 403

GET {{base_url}}/api/admin/tenant/ocr
Host: {{b_host}}
Authorization: Bearer {{b_alice_token}}
HTTP 403

# Unknown fields are refused, not ignored: a typo must not read as "off".
PUT {{base_url}}/api/admin/tenant/ocr
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "enabled": true, "engine": "tika" }
HTTP 422


# ── 2. A turns it on; B's stays off ───────────────────────────

PUT {{base_url}}/api/admin/tenant/ocr
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "enabled": true }
HTTP 200
[Asserts]
jsonpath "$.enabled" == true
jsonpath "$.available" == true

GET {{base_url}}/api/admin/tenant/ocr
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == false


# ── 3. Pictures of text ───────────────────────────────────────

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
file: file,fixtures/ocr-a.png; image/png
HTTP 201

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/ocr-twin.png; image/png
HTTP 201

POST {{base_url}}/api/files/upload
Host: {{b_host}}
Authorization: Bearer {{b_token}}
[MultipartFormData]
folder_id: {{b_home}}
file: file,fixtures/ocr-twin.png; image/png
HTTP 201
