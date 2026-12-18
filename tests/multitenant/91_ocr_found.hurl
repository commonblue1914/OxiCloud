# =============================================================
# OxiNimbus multi-tenant — what OCR found, per tenant (M3 phase B)
# =============================================================
# run.sh waited until A's pictures were read by Tika. The words below
# exist only inside the pictures (as recognised text), never in a name.
# Each question is asked once: the results cache is keyed by user and
# query.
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

# A's own scan.
GET {{base_url}}/api/search?query=ocrquokka
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.name" == "ocr-a.png"

# The picture both tenants stored: A, with OCR on, finds its copy.
GET {{base_url}}/api/search?query=ocrtwin
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.name" == "ocr-twin.png"

# B, with OCR off, finds nothing: its copy was never read (and run.sh
# checked it was never sent). Nor does it see A's.
GET {{base_url}}/api/search?query=ocrtwin
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 0

GET {{base_url}}/api/search?query=ocrquokka
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 0
