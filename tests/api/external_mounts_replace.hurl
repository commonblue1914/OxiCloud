# =============================================================
# OxiCloud — nothing is silently replaced inside an external mount
# =============================================================
# The mount provider renamed with a plain rename(2), which replaces a file
# without a word. So REST rename, move and batch move onto a taken name
# answered 200 and the other file was gone (mounts have no trash), and a
# DAV MOVE to a NEW name went through the old name in the target folder and
# replaced whatever was there. MOVE or COPY of a mount file onto a file in
# the regular storage is not supported, but removed that file before saying
# so. Pins:
#   1. REST refuses a taken name, 409;
#   2. DAV MOVE is one step: 201, or 204 for what it was asked to replace,
#      412 with Overwrite: F, 409 without a parent;
#   3. crossing between a mount and the regular storage: 405, both kept;
#   4. the mount itself is not replaced.
#
# The files are seeded on disk by `run.sh::seed_mount_fixtures` (`replace/`).
# The same for the regular storage: `move_replace_regression.hurl`.
# =============================================================

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{token}}
Content-Type: application/json
{ "label": "external_mounts_replace hurl" }
HTTP 200
[Captures]
ap_id: jsonpath "$.id"
ap_pw: jsonpath "$.password"

GET {{base_url}}/api/drives
Authorization: Bearer {{token}}
HTTP 200
[Captures]
drive_id: jsonpath "$[0].id"

POST {{base_url}}/api/admin/external-mounts
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "hurl-replace", "host_path": "{{mount_replace_root}}", "read_only": false, "drive_id": "{{drive_id}}" }
HTTP 201
[Captures]
mount_id: jsonpath "$.mount_folder_id"

GET {{base_url}}/api/folders/{{mount_id}}/resources?limit=50
Authorization: Bearer {{token}}
HTTP 200
[Captures]
x_id: jsonpath "$.items[?(@.resource.name == 'x.txt')].resource.id"
b_id: jsonpath "$.items[?(@.resource.name == 'b')].resource.id"
s_id: jsonpath "$.items[?(@.resource.name == 's')].resource.id"

# ── REST: a taken name is refused and every file stays ────────

PUT {{base_url}}/api/files/{{x_id}}/rename
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "y.txt" }
HTTP 409

PUT {{base_url}}/api/files/{{x_id}}/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "folder_id": "{{b_id}}" }
HTTP 409

POST {{base_url}}/api/batch/files/move
Authorization: Bearer {{token}}
Content-Type: application/json
{ "file_ids": ["{{x_id}}"], "target_folder_id": "{{b_id}}" }
HTTP 409

PUT {{base_url}}/api/folders/{{s_id}}/rename
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "b" }
HTTP 409

GET {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

# ── /webdav: refused, and every file stays ────────────────────

MOVE {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/y.txt
Overwrite: F
HTTP 412

MOVE {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/missing/y.txt
Overwrite: T
HTTP 409

GET {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

# ── /webdav: a new name never passes through the old one ──────

MOVE {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/b/new.txt
Overwrite: T
HTTP 201

GET {{base_url}}/webdav/hurl-replace/b/new.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

MOVE {{base_url}}/webdav/hurl-replace/b/new.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/x.txt
Overwrite: T
HTTP 201

GET {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

# ── /remote.php/dav/files: refused, and every file stays ──────

MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/x.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/y.txt
Overwrite: F
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 412

MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/x.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/missing/y.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 409

GET {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

# ── /remote.php/dav/files: a new name never passes through the old one ───

MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/x.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/b/new.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 201

GET {{base_url}}/webdav/hurl-replace/b/new.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/b/new.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/x.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 201

GET {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

# ── What MOVE is asked to replace is replaced, and nothing else ───

MOVE {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/b/y1.txt
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/hurl-replace/b/y1.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

GET {{base_url}}/webdav/hurl-replace/x.txt
Authorization: Bearer {{token}}
HTTP 404

MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/b/y1.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/b/y2.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 204

GET {{base_url}}/webdav/hurl-replace/b/y2.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/hurl-replace/b/x.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "bystander"

# Folder over folder: the old content is gone, no temporary name is left.

MOVE {{base_url}}/webdav/hurl-replace/s/
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/b/t/
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/hurl-replace/b/t/i.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/webdav/hurl-replace/b/t/old.txt
Authorization: Bearer {{token}}
HTTP 404

GET {{base_url}}/api/folders/{{b_id}}/resources?limit=50
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 3
jsonpath "$.items[?(@.resource.name == 't')].resource.name" == "t"
jsonpath "$.items[?(@.resource.name == 'x.txt')].resource.name" == "x.txt"
jsonpath "$.items[?(@.resource.name == 'y2.txt')].resource.name" == "y2.txt"

# ── Between a mount and the regular storage: refused, both kept ───

DELETE {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
HTTP *

PUT {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
Content-Type: text/plain
`regular`
HTTP 201

MOVE {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/regress-mount-replace.txt
Overwrite: T
HTTP 405

COPY {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/regress-mount-replace.txt
Overwrite: T
HTTP 405

MOVE {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/y.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/regress-mount-replace.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 405

GET {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "regular"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

MOVE {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/y.txt
Overwrite: T
HTTP 405

COPY {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/y.txt
Overwrite: T
HTTP 405

MOVE {{base_url}}/remote.php/dav/files/{{username}}/regress-mount-replace.txt
Destination: {{base_url}}/remote.php/dav/files/{{username}}/hurl-replace/y.txt
Overwrite: T
[BasicAuth]
{{username}}: {{ap_pw}}
HTTP 405

GET {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "regular"

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

# Without anything to replace it is the same answer. COPY used to say 201
# and leave a copy that the mount hides for good.

COPY {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/fresh.txt
Overwrite: T
HTTP 405

# ── The mount itself is not replaced ──────────────────────────

MOVE {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
Destination: {{base_url}}/webdav/hurl-replace/
Overwrite: T
HTTP 405

GET {{base_url}}/webdav/hurl-replace/y.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "old-y"

GET {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
HTTP 200
[Asserts]
body == "regular"

# ── Teardown ──────────────────────────────────────────────────

DELETE {{base_url}}/webdav/regress-mount-replace.txt
Authorization: Bearer {{token}}
HTTP 204

DELETE {{base_url}}/api/admin/external-mounts/{{mount_id}}
Authorization: Bearer {{token}}
HTTP 204

DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{token}}
HTTP 200
