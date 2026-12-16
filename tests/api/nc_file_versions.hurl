# =============================================================
# OxiCloud — file history over the NextCloud API
# =============================================================
# Multi-tenant fork, M2 phase E: /remote.php/dav/versions/{user}/…, the
# NextCloud door to the history that file_versions.hurl covers over REST.
# docs/architecture/file-versions.md § NextCloud clients. Pins:
#   1. PROPFIND lists the versions, each named by its content time;
#   2. GET streams a version's exact bytes, HEAD its headers;
#   3. MOVE and COPY onto restore/ bring it back, and nothing else does;
#   4. two versions of one second do not share a name;
#   5. who may not read the file learns nothing; who may not write it
#      cannot restore; a read-only credential cannot either.
# Own users; deactivated at the end by nobody, like the other scenarios'.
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
{ "username": "ncv-ann", "password": "NcvAnnPassword1!", "email": "ncv-ann@example.com", "role": "user" }
HTTP 201
[Captures]
ann_id: jsonpath "$.user.id"

POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_token}}
Content-Type: application/json
{ "username": "ncv-bo", "password": "NcvBoPassword1!", "email": "ncv-bo@example.com", "role": "user" }
HTTP 201
[Captures]
bo_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ncv-ann", "password": "NcvAnnPassword1!" }
HTTP 200
[Captures]
ann_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ncv-bo", "password": "NcvBoPassword1!" }
HTTP 200
[Captures]
bo_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{ "label": "nc versions" }
HTTP 200
[Captures]
ann_app: jsonpath "$.password"

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{ann_token}}
Content-Type: application/json
{ "label": "nc versions, read only", "scopes": "oxicloud:files:ro" }
HTTP 200
[Captures]
ann_ro_app: jsonpath "$.password"

POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{bo_token}}
Content-Type: application/json
{ "label": "nc versions" }
HTTP 200
[Captures]
bo_app: jsonpath "$.password"


# ── Three contents, two of them now history ───────────────────

PUT {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
X-OC-Mtime: 1700000100
[BasicAuth]
ncv-ann: {{ann_app}}
`first`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
X-OC-Mtime: 1700000200
[BasicAuth]
ncv-ann: {{ann_app}}
`second!`
HTTP 204

PUT {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
X-OC-Mtime: 1700000300
[BasicAuth]
ncv-ann: {{ann_app}}
`third, the current one`
HTTP 204

PROPFIND {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
Depth: 0
Content-Type: application/xml; charset=utf-8
[BasicAuth]
ncv-ann: {{ann_app}}
```
<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><oc:fileid/></d:prop></d:propfind>
```
HTTP 207
[Captures]
fileid: xpath "string(//*[local-name()='fileid'])"


# ── 1. Listing ────────────────────────────────────────────────

PROPFIND {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}
Depth: 1
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 207
[Asserts]
header "Content-Type" contains "application/xml"
# The collection itself, then newest first. The current content is the
# file, not a version.
xpath "count(//*[local-name()='response'])" == 3
xpath "count((//*[local-name()='response'])[1]//*[local-name()='collection'])" == 1
xpath "string((//*[local-name()='href'])[2])" endsWith "/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000200"
xpath "string((//*[local-name()='href'])[3])" endsWith "/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100"
xpath "string((//*[local-name()='getcontentlength'])[1])" == "7"
xpath "string((//*[local-name()='getcontentlength'])[2])" == "5"
# The Android client ignores the href and rebuilds the name from this.
xpath "string((//*[local-name()='getlastmodified'])[1])" contains "14 Nov 2023 22:16:40"

PROPFIND {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}
Depth: 0
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 207
[Asserts]
xpath "count(//*[local-name()='response'])" == 1

PROPFIND {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
Depth: 0
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 207
[Asserts]
xpath "count(//*[local-name()='response'])" == 1
xpath "string(//*[local-name()='getcontentlength'])" == "5"


# ── 2. Content ────────────────────────────────────────────────

GET {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "first"
header "Content-Disposition" startsWith "attachment"

HEAD {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000200
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Asserts]
header "Content-Length" == "7"

GET {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000999
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 404

GET {{base_url}}/remote.php/dav/versions/ncv-ann/versions/999999999/1700000100
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 404

GET {{base_url}}/remote.php/dav/versions/ncv-ann/versions/not-a-number/1700000100
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 404


# ── 3. Restore ────────────────────────────────────────────────

# A destination that is not the restore collection changes nothing.
COPY {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
Destination: {{base_url}}/remote.php/dav/files/ncv-ann/elsewhere.txt
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 400

MOVE {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 400

# A read-only credential reads the history and cannot restore from it.
GET {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
[BasicAuth]
ncv-ann: {{ann_ro_app}}
HTTP 200

MOVE {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
Destination: {{base_url}}/remote.php/dav/versions/ncv-ann/restore/target
[BasicAuth]
ncv-ann: {{ann_ro_app}}
HTTP 403

# Nor can anyone while somebody else holds a lock on the file.
LOCK {{base_url}}/webdav/history.txt
Authorization: Bearer {{ann_token}}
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

MOVE {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
Destination: {{base_url}}/remote.php/dav/versions/ncv-ann/restore/target
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 423

UNLOCK {{base_url}}/webdav/history.txt
Authorization: Bearer {{ann_token}}
Lock-Token: <{{lock_token}}>
HTTP 204

GET {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "third, the current one"

MOVE {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000100
Destination: {{base_url}}/remote.php/dav/versions/ncv-ann/restore/target
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 201
[Asserts]
header "OC-ETag" exists

GET {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "first"

# Restoring is a save: what it replaced is history now.
PROPFIND {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}
Depth: 1
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 207
[Asserts]
body contains "/versions/{{fileid}}/1700000300"

COPY {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000200
Destination: {{base_url}}/remote.php/dav/versions/ncv-ann/restore/history.txt
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 201

GET {{base_url}}/remote.php/dav/files/ncv-ann/history.txt
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Asserts]
body == "second!"

# Deleting single versions is not offered on this door.
DELETE {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}/1700000200
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 405


# ── 4. Two versions of one second ─────────────────────────────

PUT {{base_url}}/remote.php/dav/files/ncv-ann/twice.txt
X-OC-Mtime: 1700000400
[BasicAuth]
ncv-ann: {{ann_app}}
`one`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/ncv-ann/twice.txt
X-OC-Mtime: 1700000400
[BasicAuth]
ncv-ann: {{ann_app}}
`two`
HTTP 204

PUT {{base_url}}/remote.php/dav/files/ncv-ann/twice.txt
X-OC-Mtime: 1700000500
[BasicAuth]
ncv-ann: {{ann_app}}
`now`
HTTP 204

PROPFIND {{base_url}}/remote.php/dav/files/ncv-ann/twice.txt
Depth: 0
Content-Type: application/xml; charset=utf-8
[BasicAuth]
ncv-ann: {{ann_app}}
```
<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><oc:fileid/></d:prop></d:propfind>
```
HTTP 207
[Captures]
twice_id: xpath "string(//*[local-name()='fileid'])"

PROPFIND {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{twice_id}}
Depth: 1
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 207
[Captures]
twice_first: xpath "string((//*[local-name()='href'])[2])"
twice_second: xpath "string((//*[local-name()='href'])[3])"
[Asserts]
xpath "string((//*[local-name()='href'])[2])" matches "/1700000400-[0-9a-f]{8}$"
xpath "string((//*[local-name()='href'])[3])" matches "/1700000400-[0-9a-f]{8}$"
xpath "string((//*[local-name()='href'])[2])" != {{twice_second}}

GET {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{twice_id}}/1700000400
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 404

GET {{base_url}}{{twice_first}}
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Captures]
twice_first_body: body

GET {{base_url}}{{twice_second}}
[BasicAuth]
ncv-ann: {{ann_app}}
HTTP 200
[Asserts]
body != {{twice_first_body}}


# ── 5. Others ─────────────────────────────────────────────────

# Bo cannot read the file: the same 404 as for an id nobody has.
PROPFIND {{base_url}}/remote.php/dav/versions/ncv-bo/versions/{{fileid}}
Depth: 1
[BasicAuth]
ncv-bo: {{bo_app}}
HTTP 404
[Captures]
hidden: body

PROPFIND {{base_url}}/remote.php/dav/versions/ncv-bo/versions/999999999
Depth: 1
[BasicAuth]
ncv-bo: {{bo_app}}
HTTP 404
[Asserts]
body == {{hidden}}

# The URL names the user the credential belongs to.
PROPFIND {{base_url}}/remote.php/dav/versions/ncv-ann/versions/{{fileid}}
Depth: 1
[BasicAuth]
ncv-bo: {{bo_app}}
HTTP 403
