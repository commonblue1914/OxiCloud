# =============================================================
# OxiNimbus multi-tenant — after the outage; B turns OCR on (M3 phase B)
# =============================================================
# run.sh restarted fake-tika and waited until the retry read the late
# scan. A finds it now. Then B turns OCR on: its earlier picture is
# queued for Tika by the worker's backfill pass (run.sh waits for it).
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

GET {{base_url}}/api/search?query=ocrlate
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.name" == "ocr-late.png"

PUT {{base_url}}/api/admin/tenant/ocr
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "enabled": true }
HTTP 200
[Asserts]
jsonpath "$.enabled" == true
