# =============================================================
# OxiCloud multi-tenant — the cleanup job, run for every tenant
# =============================================================
# After 15_cleanup.hurl and run.sh's ageing of A's unreferenced
# manifest: the platform triggers `trash_cleanup` (trash purge + blob
# GC), which the scheduler runs once per tenant. B's identical file must
# still download byte for byte afterwards.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "password": "RootPassword1!" }
HTTP 200
[Captures]
root_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/jobs/trash_cleanup/trigger
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP *
[Asserts]
status >= 200
status < 300

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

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

GET {{base_url}}/api/files/{{b_same_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
body == "identical bytes uploaded by two tenants\n"
