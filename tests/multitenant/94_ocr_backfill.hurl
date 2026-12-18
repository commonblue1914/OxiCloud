# =============================================================
# OxiNimbus multi-tenant — B's earlier picture, read after B opted in
# =============================================================
# A new query (the earlier "ocrtwin" answer of B's is cached as empty):
# "shared scan" is the rest of the same recognised line.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

GET {{base_url}}/api/search?query=shared%20scan
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.name" == "ocr-twin.png"
