# =============================================================
# OxiCloud multi-tenant — WebDAV and the Nextcloud API (M2 phase E)
# =============================================================
# Runs after 61_resumable_expiry.hurl. docs/architecture/multi-tenancy.md
# § WebDAV and Nextcloud clients. The same owner name, the same paths and
# the same upload ids are used in both tenants on purpose: every one of
# those was once the whole key of some process-wide map. The scenario
# pins:
#   1. discovery (status, capabilities) answers per hostname;
#   2. an app password opens every sync door of the tenant that minted
#      it, and nothing on another tenant's hostname;
#   3. files, locks and chunk sessions at the same path are separate;
#   4. numeric file ids, version names, trash ids, upload URLs and drive
#      markers of another tenant answer like ids nobody has;
#   5. a pairing started on one hostname exists only there, and mints a
#      credential of that tenant only;
#   6. COPY/MOVE to another tenant's hostname is refused;
#   7. a tenant's quota is enforced and reported on these doors;
#   8. deactivating a user closes them.
# Refusals are audited with their real reason; run.sh greps the log.
#
# Cookies: Hurl's jar follows the Host header, so every login below is
# followed by a logout on the same hostname (see 50_links_and_drops.hurl).
# The pairing at the end needs browser cookies and logs in last.
# =============================================================


# ── Sessions and app passwords ────────────────────────────────

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"

POST {{base_url}}/api/admin/users
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "username": "davmate", "password": "DavMatePassword1!", "email": "davmate@a.test", "role": "user" }
HTTP 201
[Captures]
mate_id: jsonpath "$.user.id"

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "davmate", "password": "DavMatePassword1!" }
HTTP 200
[Captures]
mate_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{l_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordL1!" }
HTTP 200
[Captures]
l_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/app-passwords
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
{ "label": "dav a" }
HTTP 200
[Captures]
a_app: jsonpath "$.password"
a_app_id: jsonpath "$.id"

POST {{base_url}}/api/auth/app-passwords
Host: {{a_host}}
Authorization: Bearer {{mate_token}}
Content-Type: application/json
{ "label": "dav mate" }
HTTP 200
[Captures]
mate_app: jsonpath "$.password"

POST {{base_url}}/api/auth/app-passwords
Host: {{b_host}}
Authorization: Bearer {{b_token}}
Content-Type: application/json
{ "label": "dav b" }
HTTP 200
[Captures]
b_app: jsonpath "$.password"

POST {{base_url}}/api/auth/app-passwords
Host: {{l_host}}
Authorization: Bearer {{l_token}}
Content-Type: application/json
{ "label": "dav l" }
HTTP 200
[Captures]
l_app: jsonpath "$.password"

# B's administrator and B's own list see nothing of A's credential, and
# its id is nobody's on B.
DELETE {{base_url}}/api/auth/app-passwords/{{a_app_id}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 404

GET {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_home: jsonpath "$[0].id"


# ── 1. Discovery ──────────────────────────────────────────────

GET {{base_url}}/status.php
Host: nobody.test
HTTP 421

GET {{base_url}}/status.php
Host: {{a_host}}
HTTP 200
[Asserts]
jsonpath "$.installed" == true

# The body was built once per process, with one base URL: the first
# tenant to ask would have put its hostname in every other's.
GET {{base_url}}/ocs/v2.php/cloud/capabilities?format=json
Host: {{a_host}}
HTTP 200
[Asserts]
jsonpath "$.ocs.data.capabilities.theming.url" == "http://{{a_host}}"
jsonpath "$.ocs.data.capabilities.files.versioning" == true
jsonpath "$.ocs.data.capabilities.files.tus_support.version" == "1.0.0"
jsonpath "$.ocs.data.capabilities.files.tus_support.max_chunk_size" == 10000000

GET {{base_url}}/ocs/v2.php/cloud/capabilities?format=json
Host: {{b_host}}
HTTP 200
[Asserts]
jsonpath "$.ocs.data.capabilities.theming.url" == "http://{{b_host}}"


# ── 2. App passwords open their own tenant only ───────────────

PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{a_host}}
Depth: 0
[BasicAuth]
owner: {{a_app}}
HTTP 207

PROPFIND {{base_url}}/webdav/
Host: {{a_host}}
Depth: 0
[BasicAuth]
owner: {{a_app}}
HTTP 207

GET {{base_url}}/api/folders
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200

GET {{base_url}}/ocs/v2.php/cloud/user?format=json
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
jsonpath "$.ocs.data.id" == "owner"
jsonpath "$.ocs.data.email" == "owner@a.test"

# The requests above put A's credential in the verification cache under
# `owner` and this secret. B has an `owner` too: without the tenant in
# the key, that entry would sign A's credential in here, as A's owner.
PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{b_host}}
Depth: 0
[BasicAuth]
owner: {{a_app}}
HTTP 401

PROPFIND {{base_url}}/webdav/
Host: {{b_host}}
Depth: 0
[BasicAuth]
owner: {{a_app}}
HTTP 401

GET {{base_url}}/api/folders
Host: {{b_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 401

GET {{base_url}}/ocs/v2.php/cloud/user?format=json
Host: {{b_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 401

# The same answer as for a password nobody has.
PROPFIND {{base_url}}/webdav/
Host: {{b_host}}
Depth: 0
[BasicAuth]
owner: oxicloud-AAAAAAAAAAAAAAAAAAAAAAAA
HTTP 401

# None of that counted against B's owner.
GET {{base_url}}/ocs/v2.php/cloud/user?format=json
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 200
[Asserts]
jsonpath "$.ocs.data.email" == "owner@b.test"

# A user of another tenant is nobody here.
GET {{base_url}}/ocs/v2.php/cloud/users/davmate?format=json
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 200
[Asserts]
jsonpath "$.ocs.meta.statuscode" == 404


# ── 3. Same path, two tenants ─────────────────────────────────

PUT {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{a_host}}
X-OC-Mtime: 1700000001
[BasicAuth]
owner: {{a_app}}
`content of a, first`
HTTP 201

PUT {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{b_host}}
X-OC-Mtime: 1700000001
[BasicAuth]
owner: {{b_app}}
`content of b, first`
HTTP 201

# Both surfaces show the one file of the tenant.
GET {{base_url}}/webdav/dav-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Captures]
a_etag_v1: header "ETag"
[Asserts]
body == "content of a, first"

GET {{base_url}}/webdav/dav-mt.txt
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 200
[Asserts]
body == "content of b, first"

# WebDAV locks: the store was keyed by path alone, so A's lock on a path
# refused B's writes to the same path.
LOCK {{base_url}}/webdav/dav-mt.txt
Host: {{a_host}}
Content-Type: application/xml; charset=utf-8
[BasicAuth]
owner: {{a_app}}
```
<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:">
  <D:lockscope><D:exclusive/></D:lockscope>
  <D:locktype><D:write/></D:locktype>
  <D:owner>tenant a</D:owner>
</D:lockinfo>
```
HTTP 200
[Captures]
a_lock: xpath "string(//*[local-name()='locktoken']/*[local-name()='href'])"

PUT {{base_url}}/webdav/dav-mt.txt
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
`content of b, second`
HTTP 204

# A's token is not a key to anything on B, and cannot end A's lock there.
UNLOCK {{base_url}}/webdav/dav-mt.txt
Host: {{b_host}}
Lock-Token: <{{a_lock}}>
[BasicAuth]
owner: {{b_app}}
HTTP *
[Asserts]
status >= 400
status < 500

# In A the lock holds, on the Nextcloud door as well.
PUT {{base_url}}/webdav/dav-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`content of a, blocked`
HTTP 423

UNLOCK {{base_url}}/webdav/dav-mt.txt
Host: {{a_host}}
Lock-Token: <{{a_lock}}>
[BasicAuth]
owner: {{a_app}}
HTTP 204

PUT {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{a_host}}
X-OC-Mtime: 1700000002
If-Match: {{a_etag_v1}}
[BasicAuth]
owner: {{a_app}}
`content of a, second`
HTTP 204

PUT {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{a_host}}
If-Match: {{a_etag_v1}}
[BasicAuth]
owner: {{a_app}}
`content of a, stale`
HTTP 412

# A chunked upload is named by user and session: the same in both here,
# which used to be one folder. B writes into "its" chunk 1 between A's.
#
# The chunk names are 1 to 11 WITHOUT leading zeros, as rclone and older
# clients send them. Sorted as strings, 10 and 11 land between 1 and 2 and
# the file is stored scrambled with a 201 (upstream OxiCloud #907, fixed
# there in #1010), so the bytes are compared, not only the status.
MKCOL {{base_url}}/remote.php/dav/uploads/owner/mt-session
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 201

MKCOL {{base_url}}/remote.php/dav/uploads/owner/mt-session
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/1
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a01,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/1
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
`only chunk of b`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/2
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a02,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/3
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a03,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/4
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a04,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/5
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a05,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/6
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a06,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/7
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a07,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/8
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a08,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/9
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a09,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/10
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a10,`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-session/11
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`a11`
HTTP 201

MOVE {{base_url}}/remote.php/dav/uploads/owner/mt-session/.file
Host: {{b_host}}
Destination: http://{{b_host}}/remote.php/dav/files/owner/chunked.txt
[BasicAuth]
owner: {{b_app}}
HTTP 201

GET {{base_url}}/remote.php/dav/files/owner/chunked.txt
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 200
[Asserts]
body == "only chunk of b"

# B's assembly removed B's session, not A's.
MOVE {{base_url}}/remote.php/dav/uploads/owner/mt-session/.file
Host: {{a_host}}
Destination: http://{{a_host}}/remote.php/dav/files/owner/chunked.txt
[BasicAuth]
owner: {{a_app}}
HTTP 201

GET {{base_url}}/remote.php/dav/files/owner/chunked.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
body == "a01,a02,a03,a04,a05,a06,a07,a08,a09,a10,a11"

# Left unfinished for run.sh, which checks where the bytes are.
MKCOL {{base_url}}/remote.php/dav/uploads/owner/mt-left
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/mt-left/1
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`unfinished`
HTTP 201


# ── 4. Ids of another tenant ──────────────────────────────────

PROPFIND {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{a_host}}
Depth: 0
Content-Type: application/xml; charset=utf-8
[BasicAuth]
owner: {{a_app}}
```
<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><oc:fileid/></d:prop></d:propfind>
```
HTTP 207
[Captures]
a_fileid: xpath "string(//*[local-name()='fileid'])"

# The history of A's file, by that number: the first content, named by
# its modification time.
PROPFIND {{base_url}}/remote.php/dav/versions/owner/versions/{{a_fileid}}
Host: {{a_host}}
Depth: 1
[BasicAuth]
owner: {{a_app}}
HTTP 207
[Asserts]
xpath "count(//*[local-name()='response'])" == 2
xpath "string((//*[local-name()='href'])[2])" endsWith "/versions/{{a_fileid}}/1700000001"
xpath "string(//*[local-name()='getcontentlength'])" == "19"

GET {{base_url}}/remote.php/dav/versions/owner/versions/{{a_fileid}}/1700000001
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
body == "content of a, first"

# The number comes from one sequence for the whole server, so B can guess
# it. Every verb answers as it does for a number nobody has.
PROPFIND {{base_url}}/remote.php/dav/versions/owner/versions/{{a_fileid}}
Host: {{b_host}}
Depth: 1
[BasicAuth]
owner: {{b_app}}
HTTP 404
[Captures]
foreign_answer: body

PROPFIND {{base_url}}/remote.php/dav/versions/owner/versions/999999999
Host: {{b_host}}
Depth: 1
[BasicAuth]
owner: {{b_app}}
HTTP 404
[Asserts]
body == {{foreign_answer}}

GET {{base_url}}/remote.php/dav/versions/owner/versions/{{a_fileid}}/1700000001
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 404
[Asserts]
body == {{foreign_answer}}

MOVE {{base_url}}/remote.php/dav/versions/owner/versions/{{a_fileid}}/1700000001
Host: {{b_host}}
Destination: http://{{b_host}}/remote.php/dav/versions/owner/restore/target
[BasicAuth]
owner: {{b_app}}
HTTP 404
[Asserts]
body == {{foreign_answer}}

GET {{base_url}}/index.php/core/preview?fileId={{a_fileid}}&x=32&y=32
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 404

# In A, only who may read the file.
PROPFIND {{base_url}}/remote.php/dav/versions/davmate/versions/{{a_fileid}}
Host: {{a_host}}
Depth: 1
[BasicAuth]
davmate: {{mate_app}}
HTTP 404
[Asserts]
body == {{foreign_answer}}

# Restore, the way the desktop and web clients do it.
MOVE {{base_url}}/remote.php/dav/versions/owner/versions/{{a_fileid}}/1700000001
Host: {{a_host}}
Destination: http://{{a_host}}/remote.php/dav/versions/owner/restore/target
[BasicAuth]
owner: {{a_app}}
HTTP 201

GET {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
body == "content of a, first"

GET {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 200
[Asserts]
body == "content of b, second"

# Trash ids.
PUT {{base_url}}/remote.php/dav/files/owner/trash-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
`to the trash`
HTTP 201

DELETE {{base_url}}/remote.php/dav/files/owner/trash-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 204

PROPFIND {{base_url}}/remote.php/dav/trashbin/owner/trash/
Host: {{a_host}}
Depth: 1
[BasicAuth]
owner: {{a_app}}
HTTP 207
[Captures]
a_trash_id: xpath "string(//*[local-name()='response'][.//*[local-name()='trashbin-filename']='trash-mt.txt']/*[local-name()='href'])" regex "([0-9a-f]{8}-[0-9a-f-]{27})"

# Restoring an id that was not there used to answer 201 as if it had
# worked, and deleting one 204.
MOVE {{base_url}}/remote.php/dav/trashbin/owner/trash/{{a_trash_id}}
Host: {{b_host}}
Destination: http://{{b_host}}/remote.php/dav/trashbin/owner/restore/trash-mt.txt
[BasicAuth]
owner: {{b_app}}
HTTP 404

DELETE {{base_url}}/remote.php/dav/trashbin/owner/trash/{{a_trash_id}}
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 404

DELETE {{base_url}}/remote.php/dav/trashbin/owner/trash/3f0f5f0e-0000-4000-8000-000000000001
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 404

DELETE {{base_url}}/remote.php/dav/trashbin/davmate/trash/{{a_trash_id}}
Host: {{a_host}}
[BasicAuth]
davmate: {{mate_app}}
HTTP 404

MOVE {{base_url}}/remote.php/dav/trashbin/owner/trash/{{a_trash_id}}
Host: {{a_host}}
Destination: http://{{a_host}}/remote.php/dav/trashbin/owner/restore/trash-mt.txt
[BasicAuth]
owner: {{a_app}}
HTTP 201

GET {{base_url}}/remote.php/dav/files/owner/trash-mt.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
body == "to the trash"

# Drive markers: `user~{folder}` confines a credential to one drive. B's
# folder, and a folder nobody has. (Hurl does not parse a `~` in a
# BasicAuth name, hence the variables.)
PROPFIND {{base_url}}/remote.php/dav/files/owner~{{b_home}}/
Host: {{a_host}}
Depth: 0
[Options]
variable: marked=owner~{{b_home}}
[BasicAuth]
{{marked}}: {{a_app}}
HTTP 401

PROPFIND {{base_url}}/remote.php/dav/files/owner~3f0f5f0e-0000-4000-8000-000000000002/
Host: {{a_host}}
Depth: 0
[Options]
variable: marked=owner~3f0f5f0e-0000-4000-8000-000000000002
[BasicAuth]
{{marked}}: {{a_app}}
HTTP 401

# Resumable uploads on the WebDAV path, where the capabilities send
# clients. Metadata: filename tus-nc.txt.
POST {{base_url}}/remote.php/dav/files/owner/
Host: {{a_host}}
Tus-Resumable: 1.0.0
Upload-Length: 10
Upload-Metadata: filename dHVzLW5jLnR4dA==
Content-Type: application/offset+octet-stream
[BasicAuth]
owner: {{a_app}}
`hello`
HTTP 201
[Captures]
a_tus: header "Location"
[Asserts]
header "Location" startsWith "/remote.php/dav/uploads/owner/tus/"
header "Upload-Offset" == "5"

HEAD {{base_url}}{{a_tus}}
Host: {{b_host}}
Tus-Resumable: 1.0.0
[BasicAuth]
owner: {{b_app}}
HTTP 404

PATCH {{base_url}}{{a_tus}}
Host: {{b_host}}
Tus-Resumable: 1.0.0
Upload-Offset: 5
Content-Type: application/offset+octet-stream
[BasicAuth]
owner: {{b_app}}
`BBBBB`
HTTP 404

PATCH {{base_url}}{{a_tus}}
Host: {{a_host}}
Tus-Resumable: 1.0.0
Upload-Offset: 5
Content-Type: application/offset+octet-stream
[BasicAuth]
owner: {{a_app}}
`world`
HTTP 204
[Asserts]
header "OC-FileId" matches /^[0-9]{8,}[a-z0-9]+$/

GET {{base_url}}/remote.php/dav/files/owner/tus-nc.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 200
[Asserts]
body == "helloworld"


# ── 5. Destinations on another tenant's hostname ──────────────
# The handlers read the destination's path and ignore its host, so this
# was carried out inside A and reported as done.

MOVE {{base_url}}/remote.php/dav/files/owner/dav-mt.txt
Host: {{a_host}}
Destination: http://{{b_host}}/remote.php/dav/files/owner/stolen.txt
[BasicAuth]
owner: {{a_app}}
HTTP 502

COPY {{base_url}}/webdav/dav-mt.txt
Host: {{a_host}}
Destination: http://{{b_host}}/webdav/stolen.txt
[BasicAuth]
owner: {{a_app}}
HTTP 502

HEAD {{base_url}}/webdav/stolen.txt
Host: {{a_host}}
[BasicAuth]
owner: {{a_app}}
HTTP 404

HEAD {{base_url}}/webdav/stolen.txt
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
HTTP 404

COPY {{base_url}}/webdav/dav-mt.txt
Host: {{a_host}}
Destination: http://{{a_host}}/webdav/dav-mt-copy.txt
[BasicAuth]
owner: {{a_app}}
HTTP 201


# ── 7. Tenant quota ───────────────────────────────────────────
# L has a 100-byte quota, 60 of them used by 50_links_and_drops.hurl; its
# owner has no such limit of their own.

PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{l_host}}
Depth: 0
[BasicAuth]
owner: {{l_app}}
HTTP 207
[Asserts]
xpath "string(//*[local-name()='quota-available-bytes'])" == "40"

PROPFIND {{base_url}}/webdav/
Host: {{l_host}}
Depth: 0
[BasicAuth]
owner: {{l_app}}
HTTP 207
[Asserts]
xpath "string(//*[local-name()='quota-available-bytes'])" == "40"

GET {{base_url}}/ocs/v2.php/cloud/user?format=json
Host: {{l_host}}
[BasicAuth]
owner: {{l_app}}
HTTP 200
[Asserts]
jsonpath "$.ocs.data.quota.free" == 40

# 41 bytes.
PUT {{base_url}}/webdav/too-big.txt
Host: {{l_host}}
[BasicAuth]
owner: {{l_app}}
`0123456789012345678901234567890123456789X`
HTTP 507

PUT {{base_url}}/remote.php/dav/files/owner/too-big.txt
Host: {{l_host}}
[BasicAuth]
owner: {{l_app}}
`0123456789012345678901234567890123456789X`
HTTP 507

MKCOL {{base_url}}/remote.php/dav/uploads/owner/l-session
Host: {{l_host}}
[BasicAuth]
owner: {{l_app}}
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/l-session/1
Host: {{l_host}}
[BasicAuth]
owner: {{l_app}}
`01234567890123456789`
HTTP 201

PUT {{base_url}}/remote.php/dav/uploads/owner/l-session/2
Host: {{l_host}}
[BasicAuth]
owner: {{l_app}}
`01234567890123456789X`
HTTP 507

# The client announced 41 bytes and 20 arrived. This was assembled into a
# 20-byte file and reported as stored.
MOVE {{base_url}}/remote.php/dav/uploads/owner/l-session/.file
Host: {{l_host}}
Destination: http://{{l_host}}/remote.php/dav/files/owner/too-big-chunked.txt
OC-Total-Length: 41
[BasicAuth]
owner: {{l_app}}
HTTP 400

# An upload session of another tenant, under the same user name.
PUT {{base_url}}/remote.php/dav/uploads/owner/mt-left/2
Host: {{b_host}}
[BasicAuth]
owner: {{b_app}}
`into a's session`
HTTP 404

MOVE {{base_url}}/remote.php/dav/uploads/owner/mt-left/.file
Host: {{b_host}}
Destination: http://{{b_host}}/remote.php/dav/files/owner/left.txt
[BasicAuth]
owner: {{b_app}}
HTTP 404

PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{l_host}}
Depth: 1
[BasicAuth]
owner: {{l_app}}
HTTP 207
[Asserts]
body not contains "too-big"


# ── 5. Pairing (Login Flow v2) ────────────────────────────────

POST {{base_url}}/index.php/login/v2
Host: {{a_host}}
User-Agent: mirall/3.14
HTTP 200
[Captures]
a_poll: jsonpath "$.poll.token"
a_flow: jsonpath "$.login" regex "/login/v2/flow/([a-f0-9]+)"
[Asserts]
jsonpath "$.login" startsWith "http://{{a_host}}/"
jsonpath "$.poll.endpoint" startsWith "http://{{a_host}}/"

# The browser half. On B the flow does not exist, for a signed-in
# administrator of B, whatever is asked of it.
GET {{base_url}}/api/auth/pending-flow/{{a_flow}}
Host: {{b_host}}
HTTP 404

GET {{base_url}}/login/v2/flow/{{a_flow}}
Host: {{b_host}}
HTTP 404

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_csrf: cookie "oxicloud_csrf"

GET {{base_url}}/api/auth/pending-flow/{{a_flow}}/options
Host: {{b_host}}
HTTP 404

POST {{base_url}}/api/auth/pending-flow/{{a_flow}}/grant
Host: {{b_host}}
Content-Type: application/json
X-CSRF-Token: {{b_csrf}}
{}
HTTP 404

POST {{base_url}}/api/auth/pending-flow/{{a_flow}}/deny
Host: {{b_host}}
X-CSRF-Token: {{b_csrf}}
HTTP 204

# B's refused grant minted nothing on B, and its deny ended nothing on A.
GET {{base_url}}/api/auth/app-passwords
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.app_passwords" count == 1

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_csrf: cookie "oxicloud_csrf"

GET {{base_url}}/api/auth/pending-flow/{{a_flow}}/options
Host: {{a_host}}
HTTP 200
[Asserts]
jsonpath "$.browser_matches" == true

POST {{base_url}}/api/auth/pending-flow/{{a_flow}}/grant
Host: {{a_host}}
Content-Type: application/json
X-CSRF-Token: {{a_csrf}}
{}
HTTP 200
[Asserts]
jsonpath "$.login_name" == "owner"

# The finished pairing is collected with the poll token: on A only. A
# poll on B must also not consume it.
POST {{base_url}}/login/v2/poll
Host: {{b_host}}
[FormParams]
token: {{a_poll}}
HTTP 404

POST {{base_url}}/login/v2/poll
Host: {{a_host}}
[FormParams]
token: {{a_poll}}
HTTP 200
[Captures]
a_paired: jsonpath "$.appPassword"
[Asserts]
jsonpath "$.server" == "http://{{a_host}}"
jsonpath "$.loginName" == "owner"

PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{a_host}}
Depth: 0
[BasicAuth]
owner: {{a_paired}}
HTTP 207

PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{b_host}}
Depth: 0
[BasicAuth]
owner: {{a_paired}}
HTTP 401

# A client that disconnects revokes its own credential.
DELETE {{base_url}}/ocs/v2.php/core/apppassword?format=json
Host: {{a_host}}
[BasicAuth]
owner: {{a_paired}}
HTTP 200

PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{a_host}}
Depth: 0
[BasicAuth]
owner: {{a_paired}}
HTTP 401


# ── 8. A deactivated user's client is shut out at once ────────

# Another user's name in the URL is refused whoever that user is.
PROPFIND {{base_url}}/remote.php/dav/files/owner/
Host: {{a_host}}
Depth: 0
[BasicAuth]
davmate: {{mate_app}}
HTTP 403

PROPFIND {{base_url}}/remote.php/dav/files/davmate/
Host: {{a_host}}
Depth: 0
[BasicAuth]
davmate: {{mate_app}}
HTTP 207

PUT {{base_url}}/api/admin/users/{{mate_id}}/active
Host: {{a_host}}
Authorization: Bearer {{a_token}}
Content-Type: application/json
X-CSRF-Token: {{a_csrf}}
{ "active": false }
HTTP 200

PROPFIND {{base_url}}/remote.php/dav/files/davmate/
Host: {{a_host}}
Depth: 0
[BasicAuth]
davmate: {{mate_app}}
HTTP 401

PROPFIND {{base_url}}/webdav/
Host: {{a_host}}
Depth: 0
[BasicAuth]
davmate: {{mate_app}}
HTTP 401
