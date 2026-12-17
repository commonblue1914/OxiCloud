# =============================================================
# OxiCloud — a MOVE or COPY that replaces something loses nothing
# =============================================================
# Replacing the destination, moving and renaming were three separate
# commits, destination first. `MOVE x.txt` onto `b/y.txt` while `b` had an
# `x.txt` of its own failed half-way with 409, and `y.txt` was already gone:
# for good on /webdav, in the trash on /remote.php/dav (folders for good
# there too). Now it is one transaction behind one service
# (`placement_service.rs`), the same for every door:
#
#   1. the old name being taken in the target folder is no conflict at all,
#      and that bystander keeps its bytes;
#   2. what is replaced goes to the trash, with its versions;
#   3. a transfer that is refused leaves source and destination alone;
#   4. 201 / 204 / 409 / 412 as RFC 4918 §9.8.5 and §9.9.4 say;
#   5. the top folder of a drive is neither replaced nor moved;
#   6. a folder does not go into its own subfolder;
#   7. `a//b` is `a/b`, for the overlap check and for locks.
#
# Failures in the middle of the transaction are injected one layer down, in
# `displacement.rs`. External mounts: `external_mounts_replace.hurl`.
# Own users, one folder per door, so nothing here depends on a rerun.
# =============================================================

# ── Setup: Ann, Bo, and a shared drive that Bo may only read ───

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }
HTTP 200
[Captures]
admin_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "mr-ann", "password": "MrAnnPassword1!", "email": "mr-ann@example.com", "role": "user" }
HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "mr-ann", "password": "MrAnnPassword1!" }
HTTP 200
[Captures]
ann: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "mr-bo", "password": "MrBoPassword1!", "email": "mr-bo@example.com", "role": "user" }
HTTP 201
[Captures]
bo_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "mr-bo", "password": "MrBoPassword1!" }
HTTP 200
[Captures]
bo: jsonpath "$.access_token"

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "label": "move replace" }
HTTP 200
[Captures]
ann_app: jsonpath "$.password"

POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "mr-shared", "owner": { "type": "user", "id": "{{ann_id}}" } }
HTTP 201
[Captures]
shared_id: jsonpath "$.id"

POST {{base_url}}/api/drives/{{shared_id}}/members
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "subject": { "type": "user", "id": "{{bo_id}}" }, "role": "viewer" }
HTTP 201

# =============================================================
# /webdav
# =============================================================

MKCOL {{base_url}}/webdav/mr-dav
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/mr-dav/b
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/mr-dav/s
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/mr-dav/b/s
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/mr-dav/b/t-dav
Authorization: Bearer {{ann}}
HTTP 201

PUT {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`src`
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/x.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`bystander`
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`older`
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old`
HTTP 204

PUT {{base_url}}/webdav/mr-dav/s/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`src-i`
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/s/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`bystander-i`
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/t-dav/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-i`
HTTP 201

# ── One item, two spellings of its path ───────────────────────

# A transfer onto the same path written with `//` did not look like one onto
# itself: the item was deleted as the destination, and nothing was left to move.

COPY {{base_url}}/webdav/mr-dav/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav//s/
Overwrite: T
Depth: 0
HTTP 403

COPY {{base_url}}/webdav/mr-dav/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav//b/
Overwrite: T
Depth: 0
HTTP 409

MOVE {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav//x.txt
Overwrite: T
HTTP 403

MOVE {{base_url}}/webdav/mr-dav/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav//b
Overwrite: T
HTTP 409

GET {{base_url}}/webdav/mr-dav/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/webdav/mr-dav/b/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

# A lock on the file holds for every spelling, too.

LOCK {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Content-Type: application/xml
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>
```
HTTP 200
[Captures]
lock: header "Lock-Token"

PUT {{base_url}}/webdav/mr-dav//x.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`changed`
HTTP 423

MOVE {{base_url}}/webdav/mr-dav/s/i.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav//x.txt
Overwrite: T
HTTP 423

UNLOCK {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Lock-Token: {{lock}}
HTTP 204

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/mr-dav/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src-i"

# ── Refused: both files keep their bytes ──────────────────────

MOVE {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/y-dav.txt
Overwrite: F
HTTP 412

# `/webdav` compared with a capital F only and overwrote here.

MOVE {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/y-dav.txt
Overwrite: f
HTTP 412

MOVE {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/missing/y.txt
Overwrite: T
HTTP 409

COPY {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/y-dav.txt
Overwrite: F
HTTP 412

COPY {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/missing/y.txt
Overwrite: T
HTTP 409

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "old"

# ── The reported case: y.txt was lost, with a 409 ─────────────

MOVE {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/y-dav.txt
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/mr-dav/b/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander"

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 404

# ── The same with folders ─────────────────────────────────────

MOVE {{base_url}}/webdav/mr-dav/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/t-dav/
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/mr-dav/b/t-dav/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/webdav/mr-dav/b/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/webdav/mr-dav/s/i.txt
Authorization: Bearer {{ann}}
HTTP 404

GET {{base_url}}/api/trash/resources?limit=200
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name == 'y-dav.txt')].resource.name" == "y-dav.txt"
jsonpath "$.items[?(@.resource.name == 't-dav')].resource.name" == "t-dav"

# ── The replaced file comes back from the trash, with its history ───

GET {{base_url}}/api/trash/resources?limit=200
Authorization: Bearer {{ann}}
HTTP 200
[Captures]
y_id: jsonpath "$.items[?(@.resource.name == 'y-dav.txt')].resource.id"

# Its place is taken, so restoring must not cost the new file either.

POST {{base_url}}/api/trash/{{y_id}}/restore
Authorization: Bearer {{ann}}
HTTP 409

GET {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

MOVE {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/x.txt
Overwrite: T
HTTP 201

POST {{base_url}}/api/trash/{{y_id}}/restore
Authorization: Bearer {{ann}}
HTTP 200

GET {{base_url}}/webdav/mr-dav/b/y-dav.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "old"

GET {{base_url}}/api/files/{{y_id}}/versions
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
jsonpath "$" count == 1

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

# ── COPY replaces the same way ────────────────────────────────

PUT {{base_url}}/webdav/mr-dav/b/c-dav.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-c`
HTTP 201

MKCOL {{base_url}}/webdav/mr-dav/b/d-dav
Authorization: Bearer {{ann}}
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/d-dav/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-d`
HTTP 201

MKCOL {{base_url}}/webdav/mr-dav/b/e-dav
Authorization: Bearer {{ann}}
HTTP 201

PUT {{base_url}}/webdav/mr-dav/b/e-dav/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-e`
HTTP 201

COPY {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/c-dav.txt
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/mr-dav/b/c-dav.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/mr-dav/b/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander"

COPY {{base_url}}/webdav/mr-dav/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/d-dav/
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/mr-dav/b/d-dav/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/webdav/mr-dav/b/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

# Depth 0: the folder alone, so the old content is not in it any more.

COPY {{base_url}}/webdav/mr-dav/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/b/e-dav/
Overwrite: T
Depth: 0
HTTP 204

GET {{base_url}}/webdav/mr-dav/b/e-dav/i.txt
Authorization: Bearer {{ann}}
HTTP 404

COPY {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/new.txt
Overwrite: T
HTTP 201

GET {{base_url}}/webdav/mr-dav/new.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/api/trash/resources?limit=200
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name == 'c-dav.txt')].resource.name" == "c-dav.txt"
jsonpath "$.items[?(@.resource.name == 'd-dav')].resource.name" == "d-dav"
jsonpath "$.items[?(@.resource.name == 'e-dav')].resource.name" == "e-dav"

# =============================================================
# /webdav/@drive
# =============================================================

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/s
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s
Authorization: Bearer {{ann}}
HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/t-drive
Authorization: Bearer {{ann}}
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`src`
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/x.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`bystander`
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`older`
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old`
HTTP 204

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/s/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`src-i`
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`bystander-i`
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/t-drive/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-i`
HTTP 201

# ── One item, two spellings of its path ───────────────────────

# A transfer onto the same path written with `//` did not look like one onto
# itself: the item was deleted as the destination, and nothing was left to move.

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive//s/
Overwrite: T
Depth: 0
HTTP 403

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive//b/
Overwrite: T
Depth: 0
HTTP 409

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive//x.txt
Overwrite: T
HTTP 403

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive//b
Overwrite: T
HTTP 409

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

# ── Refused: both files keep their bytes ──────────────────────

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Overwrite: F
HTTP 412

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Overwrite: f
HTTP 412

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/missing/y.txt
Overwrite: T
HTTP 409

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Overwrite: F
HTTP 412

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/missing/y.txt
Overwrite: T
HTTP 409

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "old"

# ── The reported case: y.txt was lost, with a 409 ─────────────

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 404

# ── The same with folders ─────────────────────────────────────

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/t-drive/
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/t-drive/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/s/i.txt
Authorization: Bearer {{ann}}
HTTP 404

GET {{base_url}}/api/trash/resources?limit=200
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name == 'y-drive.txt')].resource.name" == "y-drive.txt"
jsonpath "$.items[?(@.resource.name == 't-drive')].resource.name" == "t-drive"

# ── A new name: 201 ───────────────────────────────────────────

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/y-drive.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Overwrite: T
HTTP 201

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

# ── COPY replaces the same way ────────────────────────────────

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/c-drive.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-c`
HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/d-drive
Authorization: Bearer {{ann}}
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/d-drive/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-d`
HTTP 201

MKCOL {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/e-drive
Authorization: Bearer {{ann}}
HTTP 201

PUT {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/e-drive/i.txt
Authorization: Bearer {{ann}}
Content-Type: text/plain
`old-e`
HTTP 201

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/c-drive.txt
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/c-drive.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander"

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/d-drive/
Overwrite: T
HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/d-drive/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/i.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "bystander-i"

# Depth 0: the folder alone, so the old content is not in it any more.

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/s/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/e-drive/
Overwrite: T
Depth: 0
HTTP 204

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/b/e-drive/i.txt
Authorization: Bearer {{ann}}
HTTP 404

COPY {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/new.txt
Overwrite: T
HTTP 201

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/new.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/api/trash/resources?limit=200
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name == 'c-drive.txt')].resource.name" == "c-drive.txt"
jsonpath "$.items[?(@.resource.name == 'd-drive')].resource.name" == "d-drive"
jsonpath "$.items[?(@.resource.name == 'e-drive')].resource.name" == "e-drive"

# =============================================================
# /remote.php/dav/files
# =============================================================

MKCOL {{base_url}}/remote.php/dav/files/mr-ann/mr-nc
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 201

MKCOL {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 201

MKCOL {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/s
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 201

MKCOL {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/s
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 201

MKCOL {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/t-nc
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`src`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/x.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`bystander`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`older`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`old`
HTTP 204

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/s/i.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`src-i`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/s/i.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`bystander-i`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/t-nc/i.txt
Content-Type: text/plain
[BasicAuth]
mr-ann: {{ann_app}}
`old-i`
HTTP 201

# ── One item, two spellings of its path ───────────────────────

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc//x.txt
Overwrite: T
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 403

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/s/
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc//b
Overwrite: T
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 409

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/s/i.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/s/i.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "src"

# ── Refused: both files keep their bytes ──────────────────────

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
Overwrite: F
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 412

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
Overwrite: f
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 412

# Answered 404 here until the doors shared this code.

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/missing/y.txt
Overwrite: T
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 409

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "old"

# ── The reported case: y.txt was lost, with a 409 ─────────────

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
Overwrite: T
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 204

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/x.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "bystander"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 404

# ── The same with folders ─────────────────────────────────────

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/s/
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/t-nc/
Overwrite: T
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 204

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/t-nc/i.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "src-i"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/s/i.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "bystander-i"

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/s/i.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 404

GET {{base_url}}/api/trash/resources?limit=200
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
jsonpath "$.items[?(@.resource.name == 'y-nc.txt')].resource.name" == "y-nc.txt"
jsonpath "$.items[?(@.resource.name == 't-nc')].resource.name" == "t-nc"

# ── A new name: 201 ───────────────────────────────────────────

MOVE {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/b/y-nc.txt
Destination: {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
Overwrite: T
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 201

GET {{base_url}}/remote.php/dav/files/mr-ann/mr-nc/x.txt
[BasicAuth]
mr-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "src"

# =============================================================
# Refused by permissions
# =============================================================
# Bo may read the shared drive, nothing more. The destination used to be
# removed before the source's permission was looked at: Bo lost a file of
# their own to a move that was never allowed.

PUT {{base_url}}/webdav/mine.txt
Authorization: Bearer {{bo}}
Content-Type: text/plain
`mine`
HTTP 201

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{bo}}
Destination: {{base_url}}/webdav/mine.txt
Overwrite: T
HTTP 403

GET {{base_url}}/webdav/mine.txt
Authorization: Bearer {{bo}}
HTTP 200
[Asserts]
body == "mine"

MOVE {{base_url}}/webdav/mine.txt
Authorization: Bearer {{bo}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Overwrite: T
HTTP 403

COPY {{base_url}}/webdav/mine.txt
Authorization: Bearer {{bo}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Overwrite: T
HTTP 403

GET {{base_url}}/webdav/mine.txt
Authorization: Bearer {{bo}}
HTTP 200
[Asserts]
body == "mine"

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

# =============================================================
# The top folder of a drive
# =============================================================
# Moving a file onto `/webdav/@drive/<drive>/` answered 204 and destroyed
# the whole drive: a drive hangs off its top folder.

MOVE {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/
Overwrite: T
HTTP 403

COPY {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/@drive/{{shared_id}}/
Overwrite: T
HTTP 403

MOVE {{base_url}}/webdav/@drive/{{shared_id}}/
Authorization: Bearer {{ann}}
Destination: {{base_url}}/webdav/mr-dav/drive
Overwrite: T
HTTP 403

GET {{base_url}}/webdav/@drive/{{shared_id}}/mr-drive/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

GET {{base_url}}/webdav/mr-dav/x.txt
Authorization: Bearer {{ann}}
HTTP 200
[Asserts]
body == "src"

# =============================================================
# REST: a folder into its own grandchild
# =============================================================
# Answered 200 and cut the folder off from its drive, with all its content.

GET {{base_url}}/api/drives
Authorization: Bearer {{ann}}
HTTP 200
[Captures]
root_id: jsonpath "$[?(@.kind == 'personal')].root_folder_id"

POST {{base_url}}/api/folders
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "name": "mr-loop", "parent_id": "{{root_id}}" }
HTTP 201
[Captures]
loop_id: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "name": "in", "parent_id": "{{loop_id}}" }
HTTP 201
[Captures]
in_id: jsonpath "$.id"

POST {{base_url}}/api/folders
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "name": "deep", "parent_id": "{{in_id}}" }
HTTP 201
[Captures]
deep_id: jsonpath "$.id"

PUT {{base_url}}/api/folders/{{loop_id}}/move
Authorization: Bearer {{ann}}
Content-Type: application/json
{ "parent_id": "{{deep_id}}" }
HTTP 400

PROPFIND {{base_url}}/webdav/mr-loop/in/deep/
Authorization: Bearer {{ann}}
Depth: 0
HTTP 207
