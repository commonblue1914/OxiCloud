# =============================================================
# OxiNimbus — an organization's OCR switch: the API surface (M3 phase B)
# =============================================================
# GET/PUT /api/admin/tenant/ocr. `enabled` is the organization's own
# switch; `available` says whether the server has an OCR extractor at all
# (OXICLOUD_CONTENT_EXTRACTOR=tika). This suite runs the built-in
# extractor only, so `available` is false here and nothing is sent
# anywhere whatever `enabled` says.
#
# A single-tenant install defaults to ON (it follows the server setting,
# as OpenCloud's SEARCH_EXTRACTOR_TYPE=tika does). The multi-tenant
# default (OFF), the files actually sent, outages and the backfill are
# pinned in tests/multitenant/90_ocr_switch.hurl and run.sh step 90.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "ocr-bob", "password": "OcrBobPassword1!", "email": "ocr-bob@example.com", "role": "user" }
HTTP 201
[Captures]
bob_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ocr-bob", "password": "OcrBobPassword1!" }
HTTP 200
[Captures]
bob_token: jsonpath "$.access_token"


# Single-tenant default: on; the server has no OCR extractor.
GET {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == true
jsonpath "$.available" == false

# Not an administrator: refused, read and write alike...
GET {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{bob_token}}
HTTP 403

PUT {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{bob_token}}
Content-Type: application/json
{ "enabled": false }
HTTP 403

# ...and bob's attempt changed nothing.
GET {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == true

# Closed body: a misspelt field must not read as "off".
PUT {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "enable": false }
HTTP 422

# Off, then back on: the answer is what was stored, both keys present.
PUT {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "enabled": false }
HTTP 200
[Asserts]
jsonpath "$.enabled" == false
jsonpath "$.available" == false

GET {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{admin_token}}
HTTP 200
[Asserts]
jsonpath "$.enabled" == false

PUT {{base_url}}/api/admin/tenant/ocr
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "enabled": true }
HTTP 200
[Asserts]
jsonpath "$.enabled" == true

# Cleanup: the switch is back at its default; remove Bob.
DELETE {{base_url}}/api/admin/users/{{bob_id}}
Authorization: Bearer {{admin_token}}
HTTP 200
