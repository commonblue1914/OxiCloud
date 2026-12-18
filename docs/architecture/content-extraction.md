# Content Extraction and OCR

Content search indexes the text inside files, not only their names. A
background worker reads each new blob once, extracts its text, and feeds
it to the search index. This page covers what reads the text, the
optional OCR add-on (Apache Tika) and how each organization controls it.

The queue, the per-tenant drain and the index itself are described in
`src/infrastructure/services/search_index/content_index_worker.rs` (module
doc) and in [Multi-Tenancy](/architecture/multi-tenancy) § Search. The
plan and its decisions are in `docs/plan/m3-content-protection.md` § B.

## Two extractors

| Extractor | Version tag | Reads |
|---|---|---|
| Built-in (`basic`, always present) | `rust-native-1` | Plain text and code, the text layer of PDFs, OOXML (Word, Excel, PowerPoint), OpenDocument |
| Apache Tika (`tika`, optional) | `tika-1` | Everything Tika parses, including OCR of pictures and scanned PDFs (the `-full` image ships Tesseract), legacy Office, RTF, mail, EPUB |

The built-in extractor runs in-process. Tika runs as its own service
(Apache-2.0, nothing linked into the MIT core) and is reached over HTTP
with `reqwest`, which was already a dependency.

## Two keys

OCR needs two yeses. Neither alone sends any file to Tika.

1. **The operator** sets `OXICLOUD_CONTENT_EXTRACTOR=tika` and points
   `OXICLOUD_TIKA_URL` at a Tika server. The default is `basic`, as
   OpenCloud's `SEARCH_EXTRACTOR_TYPE`.
2. **The organization's administrators** turn their switch on with
   `PUT /api/admin/tenant/ocr {"enabled": true}`. In multi-tenant mode it
   is off until they do. On a single-tenant install it is on by default,
   because there the operator is the organization and the server setting
   already says yes.

`GET /api/admin/tenant/ocr` answers `{"enabled": …, "available": …}`,
where `available` says whether the server has OCR at all. Both calls need
an administrator of the tenant (the `/api/admin` nest declares the role
and scope); a change is logged as the audit event
`tenancy.ocr_setting_set`.

The switch is stored in `storage.tenant_ocr_settings` (one row per tenant,
row-level security; no row means the mode's default). The worker reads it
through `OcrSettingService::effective`, inside the tenant's scope, with a
15 s cache: turning it off stops new sends in every process within 15 s.

## Which files go to Tika

With both keys on, the worker decides per blob (`plan_for` in the worker,
`document_format::ocr_candidate` for the file type):

| File | Built-in extractor | Tika |
|---|---|---|
| Plain text, code | yes | never |
| PDF, OOXML, OpenDocument | yes, first | only when the built-in extractor found no text (a scanned PDF reads as empty) or failed |
| Pictures (PNG, JPEG, TIFF, BMP, GIF, WebP) | no | yes |
| Legacy Office, RTF, Outlook `.msg`, `message/rfc822`, EPUB | no | yes |
| Anything else (video, audio, archives, unknown) | no | never |

The file's MIME type decides; the extension is used only when the MIME
type is empty or `application/octet-stream`. Files over
`OXICLOUD_CONTENT_INDEX_MAX_FILE_BYTES` (20 MiB, OpenCloud's limit) are
indexed by name only and never sent.

## What is stored

Each verdict goes to `storage.blob_extracted_text`, keyed by tenant and
blob hash, with its status (`ok`, `empty`, `failed`, `too_large`) and the
extractor's version tag:

- A Tika verdict replaces the built-in extractor's `empty` or `failed`
  row; it never replaces an `ok` row.
- A Tika verdict is final for its version, including `empty` and
  `failed`: the blob is not sent again until its content changes (a new
  blob) or `TIKA_EXTRACTOR_VERSION` is raised. A file Tika could not
  parse, or one that took longer than `OXICLOUD_TIKA_TIMEOUT_SECS` while
  Tika still answered, counts as that file's failure.
- Rows with a version tag the server does not know are deleted at
  startup and re-extracted.
- Identical content in two organizations is extracted once per
  organization; one organization's text is never served to another.

**Turning OCR off keeps what was extracted.** Text Tika already read stays
in the cache and in the index until the file changes, and an index
rebuild reuses it. Turning it off stops new sends, it does not forget.

## Tika being down is not "no text"

An outage must never be recorded as "this file has no text", or the file
would stay unsearchable after Tika comes back. The client tells the two
apart:

| Tika answer | Meaning |
|---|---|
| 200 with content | text (`tk:content` on Tika 4, `X-TIKA:content` on Tika 3; all embedded documents joined) |
| 200 with an exception key | the file failed to parse (final) |
| 413 | too large (final) |
| 415, 422 | the file failed (final) |
| 429, 502, 503, 504, connection refused | Tika unavailable (retry) |
| other 5xx, or a timeout | probe `GET /version`: Tika answers → the file failed; no answer → unavailable |
| other 4xx | unavailable, logged with "check `OXICLOUD_TIKA_URL`" |

When Tika is unavailable:

- the file is indexed by name now, and its queue row goes back with
  `not_before` and `attempts`: 5 s, doubling, capped at one hour, with no
  attempt limit (OpenCloud's postprocessing backoff, without its abort:
  an outage is not the file's fault);
- a circuit breaker sends nothing to Tika for 30 s after a failure, and
  the worker logs one warning per pause, not one per file;
- nothing is written to `storage.blob_extracted_text`.

## Limits and fairness

- At most 8 Tika calls per drain batch. OCR takes seconds per page, so a
  batch stops there and leaves its other rows queued; the next tenant
  gets its turn in the same tick.
- The Tika response body is capped at 16 MiB or 16 × the text cap,
  whichever is larger; over it the file counts as too large. Extracted
  text is capped by `OXICLOUD_CONTENT_INDEX_MAX_TEXT_BYTES` (1 MiB), as
  for the built-in extractor.
- One file may take `OXICLOUD_TIKA_TIMEOUT_SECS` (300 s, OpenCloud 9.3's
  `SEARCH_EXTRACTOR_TIKA_TIMEOUT`; v9.1.1 had no timeout). The connect
  timeout is 5 s.

## Turning OCR on for existing files

When an organization's switch comes on, its existing files are queued
once (`queue_ocr_backfills`, every ~30 s). Inside the tenant's scope and
one transaction, it locks the setting row, queues every live file within
the size limit that has no `ok`, `too_large` or Tika verdict yet, and
marks the backfill done (`backfill_queued_at`). Turning the switch off
clears the mark, so turning it on again queues what is still missing. A
server without OCR clears every mark at startup.

## Privacy

Tika receives file contents in plaintext. Keep it on the same host or a
private network: the Compose service (`docker compose --profile ocr up
-d`, image `apache/tika:4.3.0-full`) has no `ports:` mapping, and the
client ignores `HTTP(S)_PROXY` (`no_proxy`) so contents never go through
a proxy. File contents and extracted text are not logged; a failure logs
the blob hash and Tika's reason.

This is a per-organization choice because it is a privacy choice: an
organization that keeps OCR off has none of its bytes sent to Tika.

## Tika versions

Both Tika 3.x and 4.x work; the client uses `PUT /rmeta/text`, which both
serve, and reads either content key. Tika 4 dropped the `X-Tika-OCR-*`
request headers and `Accept` routing, so the client sends neither; OCR
settings (language, PDF strategy) are Tika's own configuration. A parse
failure arrives as HTTP 200 with an exception key
(`tk:exception:container-exception` on Tika 4,
`X-TIKA:EXCEPTION:container_exception` on Tika 3), which the client
checks before reading content.

## Tests

- Unit tests: the client against fake servers on loopback (every status
  row above), `plan_for`, the backoff, the switch service.
- Multi-tenant gate (`tests/multitenant/run.sh`, steps 90–94) against
  `fake-tika`, a test binary (`src/bin/fake-tika.rs`, feature
  `test_utils`) that returns the text after `OCRTEXT:` in the upload and
  logs what it was sent: switch off sends nothing; on, only pictures are
  sent and become searchable for their own organization only; an outage
  stores nothing and retries; recovery indexes the file; turning another
  organization on backfills its files.
- `tests/api/admin_tenant_ocr.hurl`: the endpoint's shape and gate.
- `tests/ocr/real-tika.sh` (opt-in, needs Docker): a real Tika 4.3 and
  3.4 reads a rendered PNG and an image-only PDF, and search finds both.
