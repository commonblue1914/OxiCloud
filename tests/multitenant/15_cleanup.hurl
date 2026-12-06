# =============================================================
# OxiCloud multi-tenant — A's cleanup leaves B's identical file intact
# =============================================================
# Runs after 10_two_tenants.hurl. A and B each hold `same.txt`, which
# has the same content and therefore the same content hash. A deletes
# its copy, empties its trash, and the platform runs the trash/blob
# cleanup job (once per tenant). B's copy must still download, byte for
# byte.
#
# Blob GC keeps an unreferenced blob for a one-hour grace window, so
# run.sh ages A's now-unreferenced manifest past it between this file and
# 16_gc.hurl, which runs the cleanup job and checks B again; run.sh then
# checks the blob files on disk.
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

GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_home: jsonpath "$[0].id"

GET {{base_url}}/api/files?folder_id={{a_home}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_same_id: jsonpath "$[?(@.name == 'same.txt')].id"

GET {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_home: jsonpath "$[0].id"

GET {{base_url}}/api/files?folder_id={{b_home}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_same_id: jsonpath "$[?(@.name == 'same.txt')].id"

DELETE {{base_url}}/api/files/{{a_same_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP *
[Asserts]
status >= 200
status < 300

DELETE {{base_url}}/api/trash/empty
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP *
[Asserts]
status >= 200
status < 300

GET {{base_url}}/api/files/{{a_same_id}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 404

GET {{base_url}}/api/files/{{b_same_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
body == "identical bytes uploaded by two tenants\n"
