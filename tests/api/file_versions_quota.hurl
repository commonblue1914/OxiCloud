# =============================================================
# OxiCloud — file versions count against quota, and are pruned
# oldest-first when a save needs the space
# =============================================================
# docs/architecture/file-versions.md § Quota. Decision recorded there
# (project owner, 2026-12-06): history counts against the drive and the
# owner's envelope; when a save would exceed it, the oldest versions go
# first, Nextcloud-style. A save is never refused because of history
# alone, and pruning never touches a file's current content.
#
# Fixture arithmetic: every content is 42 bytes; quota 100.
#   upload v1              → files 42                    = 42
#   save v2  (v1 kept)     → files 42 + versions 42      = 84
#   save v3  (v2 kept)     → 42 + 84 = 126 > 100 → prune v1 → 84
# so after the third save exactly one version — v2 — remains.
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
{ "username": "fvq-cy", "password": "FvqCyPassword1!", "email": "fvq-cy@example.com", "role": "user" }

HTTP 201
[Captures]
cy_id: jsonpath "$.user.id"


PUT {{base_url}}/api/admin/users/{{cy_id}}/quota
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "quota_bytes": 100 }

HTTP 200


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "fvq-cy", "password": "FvqCyPassword1!" }

HTTP 200
[Captures]
cy_token: jsonpath "$.access_token"


GET {{base_url}}/api/folders
Authorization: Bearer {{cy_token}}

HTTP 200
[Captures]
cy_home: jsonpath "$[0].id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{cy_token}}
[MultipartFormData]
folder_id: {{cy_home}}
file: file,fixtures/version-v1.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"


# The upload's usage delta is applied on a background task; give it a
# moment so the counters the settle step reads include it.
PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{cy_token}}
[Options]
delay: 300ms
[MultipartFormData]
file: file,fixtures/version-v2.txt; text/plain

HTTP 200


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{cy_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "3df1705616de31d9588dd654d7fed332a5d6e38e0116d747fb979800cd6920aa"


# The third save fits only if history makes room: it succeeds, and v1
# (the oldest) is gone while v2 stays.
PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{cy_token}}
[Options]
delay: 300ms
[MultipartFormData]
file: file,fixtures/version-v3.txt; text/plain

HTTP 200


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{cy_token}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].content_hash" == "84d3a666f73a723880fb80ad64cac09d38234fb717bd24ceb332674a07784023"


# The current content is untouched by pruning.
GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{cy_token}}

HTTP 200
[Asserts]
body == "file-versions fixture: content number 3!!\n"


# The reconcile sweep agrees with the counters: 42 (file) + 42 (one
# version). Pins that the sweep counts history — a sweep that ignored
# versions would report 42 and let history grow past the quota.
POST {{base_url}}/api/admin/jobs/usage_reconcile/trigger
Authorization: Bearer {{admin_token}}
[Options]
delay: 200ms

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{cy_token}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 84


DELETE {{base_url}}/api/admin/users/{{cy_id}}
Authorization: Bearer {{admin_token}}

HTTP 200
