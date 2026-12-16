# =============================================================
# OxiCloud multi-tenant — expiry of resumable uploads (M2 phase D)
# =============================================================
# run.sh has aged tenant A's unfinished upload past its expiry and
# passes its id as `a_expired`; B's unfinished upload (`b_keep`) is not
# expired.
#   1. A's creator gets 410 at once: the row decides, not the job.
#   2. The platform triggers `resumable_uploads_expiry` once; the
#      scheduler runs it per tenant, so A's row and bytes are removed
#      under A's context and B's are left alone (run.sh checks the rows
#      and the directories afterwards).
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"

HEAD {{base_url}}/api/uploads/tus/{{a_expired}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
HTTP 410

PATCH {{base_url}}/api/uploads/tus/{{a_expired}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
Upload-Offset: 13
Content-Type: application/offset+octet-stream
`tus-part-two-`
HTTP 410

# B's administrator clears "all expired uploads": that is B's, and A's
# expired upload is not among them. It is still there (410, not 404).
POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

DELETE {{base_url}}/api/admin/tenant/uploads?expired=true
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.removed" == 0
jsonpath "$.failed" == 0

GET {{base_url}}/api/admin/tenant/uploads?expired=true
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 0

HEAD {{base_url}}/api/uploads/tus/{{a_expired}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Tus-Resumable: 1.0.0
HTTP 410

# A's administrator sees it as expired.
GET {{base_url}}/api/admin/tenant/uploads?expired=true
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].id" == "{{a_expired}}"
jsonpath "$.items[0].expired" == true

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
