# =============================================================
# OxiCloud multi-tenant — abandoned Nextcloud chunked uploads
# =============================================================
# A client that gives up in the middle of a chunked upload sends no
# DELETE, and nothing removed its chunks: they stayed on the disk all
# tenants share. run.sh has aged tenant A's `mt-left` by two days; B's
# session below is fresh. The platform triggers the expiry job once, it
# runs per tenant, and run.sh checks both directories afterwards.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/app-passwords
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "label": "chunk expiry" }
HTTP 200
[Captures]
b_app: jsonpath "$.password"

MKCOL {{base_url}}/remote.php/dav/uploads/owner/mt-live
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-live/1
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
`still going`
HTTP 201

POST {{base_url}}/api/auth/login
Host: {{platform_host}}
Content-Type: application/json
{ "username": "root", "password": "RootPassword1!" }
HTTP 200
[Captures]
root_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/jobs/resumable_uploads_expiry/trigger
Host: {{platform_host}}
Authorization: Bearer {{root_token}}
HTTP *
[Asserts]
status >= 200
status < 300
