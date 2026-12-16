# =============================================================
# OxiCloud multi-tenant — WebDAV with every drive at the root
# =============================================================
# `OXICLOUD_WEBDAV_DRIVE_LISTING_PREFIX=""` makes `/webdav/` list the
# caller's drives instead of opening the default one. The server was
# restarted with it by run.sh, so this also pins that app passwords and
# their tenant outlive the process. Each tenant gets a shared drive of the
# same name: the name must resolve inside the tenant only.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"
a_owner: jsonpath "$.user.full.user.id"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"
b_owner: jsonpath "$.user.full.user.id"

POST {{base_url}}/api/drives
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "kind": "shared", "name": "team-mt", "owner": { "type": "user", "id": "{{a_owner}}" } }
HTTP 201

POST {{base_url}}/api/drives
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "kind": "shared", "name": "only-in-a", "owner": { "type": "user", "id": "{{a_owner}}" } }
HTTP 201

POST {{base_url}}/api/drives
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "kind": "shared", "name": "team-mt", "owner": { "type": "user", "id": "{{b_owner}}" } }
HTTP 201

PROPFIND {{base_url}}/webdav/
Host: {{a_host}}
Depth: 1
[BasicAuth]
owner: {{a_app}}
HTTP 207
[Asserts]
body contains "/webdav/team-mt"
body contains "/webdav/only-in-a"

PROPFIND {{base_url}}/webdav/
Host: {{b_host}}
Depth: 1
Authorization: Bearer {{b_token}}
HTTP 207
[Asserts]
body contains "/webdav/team-mt"
body not contains "only-in-a"

PUT {{base_url}}/webdav/team-mt/root-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`in the drive of a`
HTTP 201

GET {{base_url}}/webdav/team-mt/root-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
body == "in the drive of a"

GET {{base_url}}/webdav/team-mt/root-mt.txt
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

PROPFIND {{base_url}}/webdav/only-in-a/
Host: {{b_host}}
Depth: 0
Authorization: Bearer {{b_token}}
HTTP 404

PROPFIND {{base_url}}/webdav/
Host: {{b_host}}
Depth: 1
[BasicAuth]
owner: {{a_app}}
HTTP 401
