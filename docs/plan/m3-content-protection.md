# Multi-tenant fork — M3 plan (content protection and OCR)

Status: planned 2026-12-17 on fork `main` 1ea5fa8. Phase A in progress on
branch `claude/project-thread-3kyeia`, uncommitted.
Inputs: [`multi-tenant-m2.md`](multi-tenant-m2.md),
[`../architecture/multi-tenancy.md`](../architecture/multi-tenancy.md),
project handoff § M3.

## Scope

M3 adds content protection on top of M1's tenant isolation and M2's file
platform: OCR for search, scanning before publish, DLP rules and
sensitivity labels with quarantine and controlled release, network (IP)
rules, and protected viewing (no download, watermarked previews). Server
only; native client features are out of scope.

## Decisions this plan follows

- **OCR is an optional add-on, off by default**, set up like OpenCloud's
  Tika extractor: a separate Tika service, chosen by configuration.
- **DLP is optional and off by default per organization (tenant).** Once
  an organization turns a policy on, it **fails closed**: no verdict, a
  scanner error or an outage refuses the exposure; it never lets it through.
- **Defaults match OpenCloud v9.1.1** where we have to pick one, unless the
  OpenCloud default is unsafe.
- **Single crate, upstream layout.** Each add-on sits behind a port in
  `application/ports/` with its adapter in `infrastructure/`; no workspace
  split.

## What exists today (1ea5fa8)

- Content search: one Tantivy index for the whole server
  (`infrastructure/services/search_index/`), fed by `content_index_worker`
  from the built-in extractor (`text_extractor.rs`: plain text, PDF text
  layer, docx/xlsx/pptx, ODF). Hits are filtered by the caller's drives and
  re-checked against grants before a snippet is returned. A scanned PDF
  comes back `Empty`, an image `Unsupported`.
- **Search is forced off in multi-tenant mode**
  (`apply_multi_tenant_feature_limits`; M0 inventory: "one Tantivy index for
  the server"). With it off, no text is extracted there either, so OCR and
  DLP have nothing to work on in multi-tenant mode until search is scoped
  per tenant. That is why phase A comes first.
- `storage.blob_extracted_text` is already keyed by `(tenant_id, blob_hash)`.
- No scanning, staging, labels, quarantine, IP rules, secure view or
  watermarks. Every write door publishes the new bytes the moment they land.

## OpenCloud v9.1.1 reference defaults

Sources: docs.opencloud.eu service pages for `search`, `antivirus`,
`postprocessing`, `policies`, `graph` (read 2026-12-17).

| Setting | OpenCloud v9.1.1 | OxiNimbus today | Plan |
|---|---|---|---|
| Content extractor | `SEARCH_EXTRACTOR_TYPE=basic`; `tika` opt-in | built-in only | `OXICLOUD_CONTENT_EXTRACTOR=basic` (default) or `tika` |
| Tika address | `SEARCH_EXTRACTOR_TIKA_TIKA_URL=http://127.0.0.1:9998` | – | `OXICLOUD_TIKA_URL`, same default |
| Tika stop-word cleaning | `false` | – | same |
| Extraction size limit | `SEARCH_CONTENT_EXTRACTION_SIZE_LIMIT=20 MiB` | 32 MiB | **20 MiB** |
| Steps after upload | `POSTPROCESSING_STEPS=[]` (none) | none | none unless the organization enables a policy |
| Step retry | 5 s base, doubling, 14 retries, then abort (file kept, not reachable) | – | same |
| Virus scanner | `clamav` or `icap`; scan timeout 5 min; 10 workers | – | clamd and ICAP adapters, same defaults |
| Max scan size | 100 MB, mode `partial` (only the first 100 MB scanned) | – | to decide in phase C (fail-closed DLP vs partial scan) |
| Infected file | `delete` | – | to decide in phase C (delete vs quarantine) |
| Scanner unreachable | abort: file kept, not published | – | same (fail closed) |
| Policy engine | OPA / Rego; a missing rule denies | – | native rules in Rust, no OPA |
| Secure-view share role | exists; not in `GRAPH_AVAILABLE_ROLES` by default | – | off until an administrator enables it |

OpenCloud has no built-in DLP: it relies on an external DLP gateway over
ICAP and the `policies` step. The native detectors in phase D go beyond it,
as the handoff asks.

## Phases

| Phase | What | Why this order |
|---|---|---|
| **A** | Search per organization: content search safe to turn on in multi-tenant mode | OCR text and DLP verdicts both come out of the extraction worker, which does not run in multi-tenant mode today |
| B | OCR add-on through Tika | Needs A; self-contained, no change to who can see what |
| C | Scan before publish (held uploads, quarantine, scanner adapters) | The choke point D enforces through; riskiest, touches every write door |
| D | DLP rules and sensitivity labels, external-sharing enforcement | Needs C's verdicts and B's text |
| E | Network rules: trusted proxies, per-organization IP allow lists | Independent, small |
| F | Protected viewing: secure-view role, no original bytes, watermarked previews | Needs D's labels to decide who is restricted |

### A — Search per organization

- One index for the server, as one database holds every tenant's rows:
  every document carries its file's `tenant_id`, and every query is
  `Must`-scoped to the request's tenant before the drive filter and the
  grant re-check. A task with no tenant finds nothing.
- The extraction worker drains the queue per tenant under that tenant's
  scope (row-level security, its blob namespace), never platform scope,
  for anything that reads a blob. Suspended tenants are skipped.
- The queue triggers copy the file row's tenant into the queue row.
- Lift the multi-tenant block on search (`/api/search`, `/suggest`, GET
  only) once the two-tenant tests pass.
- Extraction size limit 32 MiB → 20 MiB (OpenCloud).
- Evidence: two tenants with the same words in names and content, and one
  byte-identical file; each sees only its own names, snippets, counts and
  suggestions; the identical content is extracted once per tenant;
  existing single-tenant search tests unchanged.

Rejected: one index directory per tenant. Each open Tantivy index keeps
its own writer (a thread and up to 64 MiB of heap) and reader, so memory
grows with the number of tenants, and the worker would juggle open
writers. The isolation it adds over a mandatory tenant term is the same
the database gives with row-level security. Deleting a tenant's documents
is one `delete_term` on `tenant_id`, to be wired in when tenant deletion
exists.

**Result (built 2026-12-17 on 1ea5fa8, merged as PR 10).**

- Index schema version 3 (adds `tenant_id`): an existing index is wiped
  and reseeded once on upgrade; extracted text in
  `storage.blob_extracted_text` is kept, so the reseed re-reads no blob
  it already has text for.
- Migration `20261217000000_search_index_queue_tenant.sql`: the queue
  triggers copy `tenant_id`; index on `(tenant_id, id)` for the
  per-tenant drain.
- Multi-tenant mode serves `GET`/`HEAD` `/api/search` and
  `/api/search/suggest`; the other search routes (cache flush) stay
  refused. A share visitor gets 403 from the policy gate, as before.
- Two behaviours kept from before, now pinned in the gate test:
  `total` counts name matches only; suggestions without `folder_id`
  cover root-level items only.
- Checks: `cargo fmt`, `clippy -D warnings` clean; unit 1,802;
  integration 1,968 (including the 13 Docker-backed tests; one hit a
  Docker Hub pull limit and passed on re-run); Hurl API 175 files /
  4,524 requests; multi-tenant gate passes with the new
  `tests/multitenant/80_search.hurl` (17 requests) and its database
  checks (shared file extracted once per tenant, queues drained, index
  version 3, no tenant-scope warnings in the log). Red check: without
  the tenant clause, `tenant_clause_alone_keeps_tenants_apart` fails.

### B — OCR add-on (Tika)

- The built-in extractor stays the default; Tika is a second extractor
  behind a plain HTTP client. `reqwest` is already a dependency: no new
  crate.
- Server setting picks the extractor (default `basic`); a per-tenant switch,
  default off, on top of it.
- Only what the built-in extractor cannot read goes to Tika: images (JPEG,
  PNG, TIFF), PDFs without a text layer, formats it does not know (legacy
  Office, RTF, mail). The cache row is tagged with the extractor version so
  only those blobs are re-processed when OCR is switched on.
- Tika unreachable or timing out is transient: nothing stored, retried
  later. It is never recorded as "this file has no text".
- Size, time and queue limits; a Compose profile with the Apache Tika
  "full" image (Tesseract inside). Tika is Apache-2.0 and runs as its own
  service, so nothing is linked into the MIT core.
- Evidence: unit and Hurl tests against a fake Tika (text, outage, retry,
  tenant switch off = nothing sent); a real Tika run with a synthetic
  scanned PDF and PNG.

**Result (built 2026-12-17 on main 456dc3a, not yet merged).** Design:
`docs/architecture/content-extraction.md`.

- Settings: `OXICLOUD_CONTENT_EXTRACTOR=basic|tika` (default `basic`),
  `OXICLOUD_TIKA_URL` (default `http://127.0.0.1:9998`, as OpenCloud),
  `OXICLOUD_TIKA_TIMEOUT_SECS` (default 300: OpenCloud 9.3 added this
  timeout with that default; v9.1.1 had none, and an unbounded wait is
  not a safe default). All three are in `example.env`, the config-file
  table and the example TOML.
- Per-organization switch: `GET`/`PUT /api/admin/tenant/ocr`, table
  `storage.tenant_ocr_settings` (migration
  `20261217010000_ocr_setting_and_index_retry.sql`). Off by default in
  multi-tenant mode; on by default on a single-tenant install, where the
  server setting is the organization's choice.
- Routing (`plan_for`, `document_format::ocr_candidate`): pictures and
  legacy formats go to Tika; PDFs and office files only when the
  built-in extractor found no text; plain text never.
- Outage: the file is indexed by name and queued again with
  `not_before`/`attempts` (5 s doubling to one hour, no attempt limit);
  a 30 s circuit breaker; nothing cached. A timeout while Tika still
  answers its health probe (`GET /version`) counts as that file's
  failure, not an outage: otherwise one file that stalls Tika would be
  retried forever. At most 8 Tika calls per batch. Switching on queues
  the organization's existing files once.
- Tika runs as a Compose service under the `ocr` profile
  (`apache/tika:4.3.0-full`, no published port). The client speaks
  `PUT /rmeta/text`, which Tika 3 and 4 both serve.
- Instead of the "extractor port" planned above, the worker holds a
  concrete Tika client and a pure routing function (`plan_for`): there
  is one implementation of each, and the routing is what the unit tests
  pin.
- Kept on purpose: turning the switch off stops new sends but keeps the
  text Tika already extracted (in the cache and the index) until the
  file changes.
- Checks: `cargo fmt`, `clippy -D warnings` clean; frontend
  `npm run check` and Vitest 1,209; unit 1,821; integration 1,987
  (including the 13 Docker-backed tests); Hurl API 176 files / 4,532
  requests including the new `tests/api/admin_tenant_ocr.hurl`;
  multi-tenant gate passes (21 files, 527 requests) with steps 90–94
  against `fake-tika`: switch off sends nothing, only pictures are sent,
  outage stores nothing and retries, recovery indexes, switching another
  organization on backfills; 4 sends in all. `tests/ocr/real-tika.sh`
  passes against `apache/tika:4.3.0-full` and `3.4.0.0-full` (a
  rendered PNG and an image-only PDF become searchable).

### C — Scan before publish

- Only for organizations that enabled a policy. New bytes from every door
  (REST, tus, WebDAV, Nextcloud, drops, version restore, later WOPI) are
  held as `processing` until the required steps pass. An overwrite keeps
  serving the previous clean content until the new one passes.
- States `processing`, `clean`, `quarantined`, `failed`, visible in the API.
- Scanner adapters: ICAP (RFC 3507; covers ClamAV through c-icap and
  commercial DLP gateways) and clamd.
- Retry and backoff as OpenCloud; scanner down = files stay held.
- Quarantine: organization administrators can release or delete, audited.
- Evidence: allow, deny, outage, retry, oversize, encrypted or unreadable
  input, and every write door held.

### D — DLP rules and sensitivity labels

- Per-tenant label list and policy, off by default (same pattern as the
  link policy: port, service, `GET/PUT /api/admin/tenant/...`).
- Built-in detectors over extracted text (OCR text included once B is on):
  payment card numbers with a Luhn check, IBAN, US SSN, custom keywords and
  patterns.
- Actions: apply a label, block sharing outside the organization,
  quarantine.
- Enforcement in the service layer beside the link policy: public link
  creation and every visit, grants to external users. Fail closed when a
  file is unscanned or the scanner is down. Audit `dlp.denied` with reasons
  `matched_rule`, `not_scanned`, `scanner_unavailable`.
- A re-scan job when a policy is turned on or changed; label changes only
  by authorized users, audited.
- Evidence: allow, deny, relabel and retry across REST and DAV doors.

### E — Network rules

- A trusted-proxy list decides which hop's address is the client's.
- Per-tenant CIDR allow rules for sign-in, API and sync.
- Evidence: allowed and blocked addresses on each door; a forged
  `X-Forwarded-For` from an untrusted hop is ignored.

### F — Protected viewing

- A "can view (secure)" role, off until an administrator enables it.
- Such a viewer never receives original bytes on any door: download,
  range, ZIP, WebDAV and Nextcloud, versions, thumbnails above preview size,
  public links, WOPI.
- Server-rendered previews with the viewer's name and time baked in; images
  and PDFs first, other formats refused until a renderer exists. The PDF
  page renderer runs as a separate process; its licence is checked first.
- Evidence: a secure viewer tries every door and gets no original bytes.

## Open choices (asked when the phase starts)

- C: an infected upload is deleted (OpenCloud default) or quarantined.
- C: a file over the scan size limit is scanned in part (OpenCloud) or held
  for review (fail closed).
- F: which PDF page renderer.

## Working rules

Each phase is built and tested in full before it is committed, and merged
as its own pull request, as in M2.
