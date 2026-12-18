# =============================================================
# OxiNimbus multi-tenant — a scan stored while Tika is down (M3 phase B)
# =============================================================
# run.sh stopped fake-tika before this. The upload itself succeeds; its
# text cannot be read yet. run.sh then checks the file was queued again
# for later, and that nothing recorded it as a file without text.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_home: jsonpath "$[0].id"

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/ocr-late.png; image/png
HTTP 201
