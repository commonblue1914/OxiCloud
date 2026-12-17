# =============================================================
# OxiNimbus multi-tenant — search per tenant (M3 phase A)
# =============================================================
# Search was forced off in multi-tenant mode until M3: the server has one
# content index and its worker drained the queue without a tenant. Now
# every index document carries its tenant, every query is scoped to the
# request's, and the worker drains each tenant inside that tenant's scope.
#
# Two tenants store files with the same words in their names and their
# content, and one file with byte-identical content (one blob per
# tenant, two rows of cached text). Each tenant must find its own files,
# names, snippets, counts and suggestions, and nothing of the other's.
#
# The results cache is keyed by user and query, so every question below
# is asked once, after the content index has had time to catch up.
# =============================================================

POST {{base_url}}/api/auth/login
Host: {{a_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordA1!" }
HTTP 200
[Captures]
a_token: jsonpath "$.access_token"

POST {{base_url}}/api/auth/login
Host: {{b_host}}
Content-Type: application/json
{ "username": "owner", "password": "OwnerPasswordB1!" }
HTTP 200
[Captures]
b_token: jsonpath "$.access_token"

GET {{base_url}}/api/folders
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Captures]
a_home: jsonpath "$[0].id"

GET {{base_url}}/api/folders
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Captures]
b_home: jsonpath "$[0].id"


# ── 1. Each tenant stores its files ───────────────────────────

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/search-a.txt; text/plain
HTTP 201
[Captures]
a_doc_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Host: {{b_host}}
Authorization: Bearer {{b_token}}
[MultipartFormData]
folder_id: {{b_home}}
file: file,fixtures/search-b.txt; text/plain
HTTP 201
[Captures]
b_doc_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[MultipartFormData]
folder_id: {{a_home}}
file: file,fixtures/search-twin.txt; text/plain
HTTP 201
[Captures]
a_twin_id: jsonpath "$.id"

POST {{base_url}}/api/files/upload
Host: {{b_host}}
Authorization: Bearer {{b_token}}
[MultipartFormData]
folder_id: {{b_home}}
file: file,fixtures/search-twin.txt; text/plain
HTTP 201
[Captures]
b_twin_id: jsonpath "$.id"


# ── 2. Names (SQL under row-level security) ───────────────────

# "search-" names a file in each tenant. A sees its own two, never B's.
GET {{base_url}}/api/search?query=search-
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items[*].resource.id" contains "{{a_doc_id}}"
jsonpath "$.items[*].resource.id" contains "{{a_twin_id}}"
jsonpath "$.items[*].resource.id" not contains "{{b_doc_id}}"
jsonpath "$.items[*].resource.id" not contains "{{b_twin_id}}"
jsonpath "$.items[*].resource.name" not contains "search-b.txt"

# B's file name, asked by A: nothing, and a count of nothing.
GET {{base_url}}/api/search?query=search-b
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 0
jsonpath "$.total" == 0

# Suggestions are per folder (without `folder_id` they cover root-level
# items only). A naming B's home folder gets nothing of it.
GET {{base_url}}/api/search/suggest?query=search-b&folder_id={{b_home}}
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.suggestions" count == 0
body not contains "{{b_doc_id}}"

# Control: B's own suggestions do find it, so the refusal above is the
# tenant, not the query.
GET {{base_url}}/api/search/suggest?query=search-b&folder_id={{b_home}}
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.suggestions[*].id" contains "{{b_doc_id}}"


# ── 3. Content (the shared index, scoped per tenant) ──────────

# The words appear only inside the files, never in a name, so a hit here
# came from the content index. The delay lets the worker drain the queue
# (1.5 s cadence) before the first, cached, answer.
GET {{base_url}}/api/search?query=zephyrcanary
Host: {{a_host}}
Authorization: Bearer {{a_token}}
[Options]
delay: 4000ms
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.id" == "{{a_doc_id}}"
jsonpath "$.items[0].meta.snippet" contains "tenant A"
body not contains "tenant B"
body not contains "{{b_doc_id}}"
# (`total` counts name matches only, by design: search_service.rs.)
jsonpath "$.total" == 0

GET {{base_url}}/api/search?query=zephyrcanary
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.id" == "{{b_doc_id}}"
jsonpath "$.items[0].meta.snippet" contains "tenant B"
body not contains "tenant A"
body not contains "{{a_doc_id}}"

# Byte-identical content: one blob and one cached text per tenant. Each
# tenant finds its own copy only.
GET {{base_url}}/api/search?query=zephyrtwin
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.id" == "{{a_twin_id}}"
body not contains "{{b_twin_id}}"

GET {{base_url}}/api/search?query=zephyrtwin
Host: {{b_host}}
Authorization: Bearer {{b_token}}
HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].resource.id" == "{{b_twin_id}}"
body not contains "{{a_twin_id}}"

# A word only B's file holds: A gets no hit, no snippet and no count.
GET {{base_url}}/api/search?query=edition%20B
Host: {{a_host}}
Authorization: Bearer {{a_token}}
HTTP 200
[Asserts]
jsonpath "$.items[*].resource.id" not contains "{{b_doc_id}}"
body not contains "tenant B"
