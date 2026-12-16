# =============================================================
# OxiCloud — the write rules hold on every WebDAV and NextCloud door
# =============================================================
# Multi-tenant fork, M2 phase E. Rules that the REST and tus doors kept
# and one or more of these doors did not. Pins:
#   1. chunks named 1..11 without leading zeros assemble in NUMERIC order,
#      compared byte for byte. Sorted as strings, 10 and 11 land between 1
#      and 2: the client gets 201 and the stored file is scrambled
#      (upstream OxiCloud #907, fixed there in #1010);
#   2. chunks that do not add up to the client's `OC-Total-Length` are not
#      assembled (400): a truncated file was stored with a 201;
#   3. the MOVE that assembles chunks honours `If:` entity tags (412), as
#      the NextCloud desktop client sends them, and WebDAV locks (423);
#   4. a shared drive's own quota refuses PUT and assembly (507), where
#      only the user's quota was checked;
#   5. trash items that are not there answer 404, where restoring one
#      answered 201 and deleting one 204;
#   6. tus uploads on the WebDAV folder URL, where the capabilities'
#      `files.tus_support` sends clients, with WebDAV's preconditions.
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
{ "username": "ncw-cy", "password": "NcwCyPassword1!", "email": "ncw-cy@example.com", "role": "user" }
HTTP 201
[Captures]
cy_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ncw-cy", "password": "NcwCyPassword1!" }
HTTP 200
[Captures]
cy_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{cy_token}}
Content-Type: application/json
{ "label": "nc write rules" }
HTTP 200
[Captures]
app: jsonpath "$.password"


# ── 1, 2. Chunk order and size ───────────────────────────────────

MKCOL {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded
[BasicAuth]
ncw-cy: {{app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/1
[BasicAuth]
ncw-cy: {{app}}
`c01,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/2
[BasicAuth]
ncw-cy: {{app}}
`c02,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/3
[BasicAuth]
ncw-cy: {{app}}
`c03,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/4
[BasicAuth]
ncw-cy: {{app}}
`c04,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/5
[BasicAuth]
ncw-cy: {{app}}
`c05,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/6
[BasicAuth]
ncw-cy: {{app}}
`c06,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/7
[BasicAuth]
ncw-cy: {{app}}
`c07,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/8
[BasicAuth]
ncw-cy: {{app}}
`c08,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/9
[BasicAuth]
ncw-cy: {{app}}
`c09,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/10
[BasicAuth]
ncw-cy: {{app}}
`c10,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/11
[BasicAuth]
ncw-cy: {{app}}
`c11`
HTTP 201

# A chunk is missing according to the client's own count (43 bytes are
# here): this was stored as the complete file. The chunks stay.
MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
OC-Total-Length: 47
[BasicAuth]
ncw-cy: {{app}}
HTTP 400

GET {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 404

MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
OC-Total-Length: 43
[BasicAuth]
ncw-cy: {{app}}
HTTP 201

# The session is gone with its assembly. A late chunk and a repeated MOVE
# say so; both were a 500.
PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/12
[BasicAuth]
ncw-cy: {{app}}
`late`
HTTP 404

MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/unpadded/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 404

GET {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Captures]
old_etag: header "ETag"
[Asserts]
body == "c01,c02,c03,c04,c05,c06,c07,c08,c09,c10,c11"


# ── 3. Conditional and locked assembly ────────────────────────

PUT {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
`saved by another client`
HTTP 204

MKCOL {{base_url}}/remote.php/dav/uploads/ncw-cy/stale
[BasicAuth]
ncw-cy: {{app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy/stale/00001
[BasicAuth]
ncw-cy: {{app}}
`based on the old content`
HTTP 201

MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/stale/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
If: <{{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt> ([{{old_etag}}])
[BasicAuth]
ncw-cy: {{app}}
HTTP 412

GET {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Captures]
new_etag: header "ETag"
[Asserts]
body == "saved by another client"

LOCK {{base_url}}/webdav/unpadded.txt
Authorization: Bearer {{cy_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>an editor</D:owner>
</D:lockinfo>
```
HTTP 200
[Captures]
lock_token: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"

MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/stale/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 423

POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 5
Upload-Metadata: filename dW5wYWRkZWQudHh0
[BasicAuth]
ncw-cy: {{app}}
HTTP 423

UNLOCK {{base_url}}/webdav/unpadded.txt
Authorization: Bearer {{cy_token}}
Lock-Token: <{{lock_token}}>
HTTP 204

# The chunks outlive both refusals; with the current tag the same MOVE
# succeeds.
MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/stale/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
If: <{{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt> ([{{new_etag}}])
[BasicAuth]
ncw-cy: {{app}}
HTTP 201

# A session without a single chunk, and no total to say that is right: it
# emptied the file. (Creating an empty file that way stays allowed, see
# nc_multidrive_move_regression.hurl.)
MKCOL {{base_url}}/remote.php/dav/uploads/ncw-cy/nothing
[BasicAuth]
ncw-cy: {{app}}
HTTP 201

MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy/nothing/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 400

GET {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Captures]
current_etag: header "ETag"
[Asserts]
body == "based on the old content"


# ── 4. A shared drive's quota ─────────────────────────────────

POST {{base_url}}/api/drives
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "kind": "shared", "name": "ncw-tight", "owner": { "type": "user", "id": "{{cy_id}}" }, "quota_bytes": 20 }
HTTP 201
[Captures]
tight_root: jsonpath "$.root_folder_id"

# Hurl does not parse a `~` in a BasicAuth name, hence the variable.
PUT {{base_url}}/remote.php/dav/files/ncw-cy~{{tight_root}}/over.txt
[Options]
variable: tight_user=ncw-cy~{{tight_root}}
[BasicAuth]
{{tight_user}}: {{app}}
`twenty-one bytes long`
HTTP 507

PUT {{base_url}}/webdav/@drive/ncw-tight/over.txt
Authorization: Bearer {{cy_token}}
`twenty-one bytes long`
HTTP 507

MKCOL {{base_url}}/remote.php/dav/uploads/ncw-cy~{{tight_root}}/tight
[BasicAuth]
{{tight_user}}: {{app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/ncw-cy~{{tight_root}}/tight/00001
[BasicAuth]
{{tight_user}}: {{app}}
`twenty-one bytes long`
HTTP 507

# No chunk was accepted: an empty file was stored in place of the 21 bytes.
MOVE {{base_url}}/remote.php/dav/uploads/ncw-cy~{{tight_root}}/tight/.file
Destination: {{base_url}}/remote.php/dav/files/ncw-cy~{{tight_root}}/over-chunked.txt
OC-Total-Length: 21
[BasicAuth]
{{tight_user}}: {{app}}
HTTP 400

PROPFIND {{base_url}}/remote.php/dav/files/ncw-cy~{{tight_root}}/
Depth: 1
[BasicAuth]
{{tight_user}}: {{app}}
HTTP 207
[Asserts]
body not contains "over"

PUT {{base_url}}/remote.php/dav/files/ncw-cy~{{tight_root}}/fits.txt
[BasicAuth]
{{tight_user}}: {{app}}
`fits`
HTTP 201


# ── 5. Trash items that are not there ─────────────────────────

MOVE {{base_url}}/remote.php/dav/trashbin/ncw-cy/trash/3f0f5f0e-0000-4000-8000-00000000000a
Destination: {{base_url}}/remote.php/dav/trashbin/ncw-cy/restore/x.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 404

DELETE {{base_url}}/remote.php/dav/trashbin/ncw-cy/trash/3f0f5f0e-0000-4000-8000-00000000000a
[BasicAuth]
ncw-cy: {{app}}
HTTP 404

DELETE {{base_url}}/remote.php/dav/trashbin/ncw-cy/trash/not-an-id
[BasicAuth]
ncw-cy: {{app}}
HTTP 404


# ── 6. tus on the WebDAV path ─────────────────────────────────
# Metadata values are base64: dW5wYWRkZWQudHh0 = unpadded.txt,
# dHVzLWRhdi50eHQ= = tus-dav.txt.

POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 11
Upload-Metadata: filename dHVzLWRhdi50eHQ=
Content-Type: application/offset+octet-stream
[BasicAuth]
ncw-cy: {{app}}
`tus `
HTTP 201
[Captures]
upload: header "Location"
[Asserts]
header "Location" startsWith "/remote.php/dav/uploads/ncw-cy/tus/"
header "Upload-Offset" == "4"

HEAD {{base_url}}{{upload}}
Tus-Resumable: 1.0.0
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Asserts]
header "Upload-Offset" == "4"

PATCH {{base_url}}{{upload}}
Tus-Resumable: 1.0.0
Upload-Offset: 4
Content-Type: application/offset+octet-stream
[BasicAuth]
ncw-cy: {{app}}
`on dav!`
HTTP 204
[Captures]
tus_oc_id: header "OC-FileId"

# The id a client stores must be the one PROPFIND reports.
PROPFIND {{base_url}}/remote.php/dav/files/ncw-cy/tus-dav.txt
Depth: 0
[BasicAuth]
ncw-cy: {{app}}
HTTP 207
[Asserts]
xpath "string(//*[local-name()='id'])" == {{tus_oc_id}}

GET {{base_url}}/remote.php/dav/files/ncw-cy/tus-dav.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Asserts]
body == "tus on dav!"

# "Only if the name is free": it was not read here, and the file was
# replaced.
POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 3
Upload-Metadata: filename dHVzLWRhdi50eHQ=
Content-Type: application/offset+octet-stream
If-None-Match: *
[BasicAuth]
ncw-cy: {{app}}
`new`
HTTP 412

# A lock taken while the upload is open holds too. It was looked at only
# when the upload was created, so the last PATCH saved over it.
POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 5
Upload-Metadata: filename dHVzLWRhdi50eHQ=
[BasicAuth]
ncw-cy: {{app}}
HTTP 201
[Captures]
late_upload: header "Location"

LOCK {{base_url}}/webdav/tus-dav.txt
Authorization: Bearer {{cy_token}}
Content-Type: application/xml; charset=utf-8
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>an editor</D:owner>
</D:lockinfo>
```
HTTP 200
[Captures]
late_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"

PATCH {{base_url}}{{late_upload}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Content-Type: application/offset+octet-stream
[BasicAuth]
ncw-cy: {{app}}
`later`
HTTP 423

GET {{base_url}}/remote.php/dav/files/ncw-cy/tus-dav.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Asserts]
body == "tus on dav!"

UNLOCK {{base_url}}/webdav/tus-dav.txt
Authorization: Bearer {{cy_token}}
Lock-Token: <{{late_lock}}>
HTTP 204

PATCH {{base_url}}{{late_upload}}
Tus-Resumable: 1.0.0
Upload-Offset: 0
Content-Type: application/offset+octet-stream
[BasicAuth]
ncw-cy: {{app}}
`later`
HTTP 204

GET {{base_url}}/remote.php/dav/files/ncw-cy/tus-dav.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Asserts]
body == "later"

# `If-Match` takes the ETag as WebDAV writes it: stale, then current.
POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 3
Upload-Metadata: filename dW5wYWRkZWQudHh0
Content-Type: application/offset+octet-stream
If-Match: {{old_etag}}
[BasicAuth]
ncw-cy: {{app}}
`new`
HTTP 412

POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 3
Upload-Metadata: filename dW5wYWRkZWQudHh0
Content-Type: application/offset+octet-stream
If-Match: {{current_etag}}
[BasicAuth]
ncw-cy: {{app}}
`new`
HTTP 201
[Asserts]
header "OC-FileId" exists
header "ETag" exists

GET {{base_url}}/remote.php/dav/files/ncw-cy/unpadded.txt
[BasicAuth]
ncw-cy: {{app}}
HTTP 200
[Asserts]
body == "new"

POST {{base_url}}/remote.php/dav/files/ncw-cy/no-such-folder/
Tus-Resumable: 1.0.0
Upload-Length: 3
Upload-Metadata: filename dW5wYWRkZWQudHh0
[BasicAuth]
ncw-cy: {{app}}
HTTP 404

# The URL names the folder; metadata cannot aim the upload elsewhere.
# folder_id ZmU2… = {{tight_root}} would be another drive.
POST {{base_url}}/remote.php/dav/files/ncw-cy/
Tus-Resumable: 1.0.0
Upload-Length: 3
Upload-Metadata: filename dW5wYWRkZWQudHh0,folder_id M2YwZjVmMGUtMDAwMC00MDAwLTgwMDAtMDAwMDAwMDAwMDBh
[BasicAuth]
ncw-cy: {{app}}
HTTP 400

# A POST that is not tus is still refused.
POST {{base_url}}/remote.php/dav/files/ncw-cy/
[BasicAuth]
ncw-cy: {{app}}
`x`
HTTP 405
