#!/usr/bin/env bash
# =============================================================
# OxiCloud – resumable uploads: resume after a cut-off request, expiry
# =============================================================
# Multi-tenant fork, M2 phase D. The two things about tus that a
# declarative .hurl file cannot do (the rest is in
# tus_resumable_upload.hurl):
#
#   A. RESUME. A PATCH whose connection dies half way. The bytes that
#      arrived must be kept, HEAD must report exactly that many, and a
#      second PATCH from that offset must finish a file whose content is
#      byte-identical to the source. Needs a client that hangs up.
#
#   B. EXPIRY. An upload past `Upload-Expires` answers 410 to its creator
#      at once (the row decides, not the cleanup job), and the
#      `resumable_uploads_expiry` job then removes its row AND its bytes.
#      Needs the database clock: the upload is aged with one UPDATE
#      rather than by waiting out the 24 h default.
#
#   C. ADMIN CLEAN. An administrator lists and clears expired uploads.
#
#   D. RANGE. Slices of a streamed (12 MiB) file: 206 and identical bytes.
#
# Called by run.sh; can be run standalone against a running test server:
#   bash tests/api/tus_resume_check.sh
# =============================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
COMPOSE_FILE="$REPO_ROOT/tests/common/docker-compose.test.yml"
STORAGE_PATH="${OXICLOUD_STORAGE_PATH:-$REPO_ROOT/tests/api/storage}"

# shellcheck source=test.env
source "$SCRIPT_DIR/test.env"

log()  { echo "[tus-resume] $*"; }
fail() { echo $'\e[31m'"[tus-resume] FAIL: $*"$'\e[0m' >&2; exit 1; }

# psql inside the compose container; `< /dev/null` because `docker compose
# exec` drains stdin (see rechunk_legacy_check.sh).
sql() {
  docker compose -f "$COMPOSE_FILE" exec -T postgres-test \
    psql -U oxicloud_test -d oxicloud_test -tAqc "$1" \
    < /dev/null \
    2> >(grep -v 'Executing external compose provider' >&2)
}

b64() { printf '%s' "$1" | base64 -w0; }

# One response header, lower-cased name, CR stripped.
hdr() { grep -i "^$2:" "$1" | tail -1 | cut -d' ' -f2- | tr -d '\r'; }

TOKEN=$(curl -sf -X POST "$base_url/api/auth/login" \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$username\",\"password\":\"$password\"}" \
  | jq -r '.access_token')
[[ -z "$TOKEN" || "$TOKEN" == "null" ]] && fail "login failed"
AUTH="Authorization: Bearer $TOKEN"
TUS="Tus-Resumable: 1.0.0"
OCTETS="Content-Type: application/offset+octet-stream"

HOME_ID=$(curl -sf -H "$AUTH" "$base_url/api/folders" | jq -r '.[0].id')
FOLDER_ID=$(curl -sf -X POST -H "$AUTH" -H "Content-Type: application/json" \
  -d "{\"name\":\"tus-resume-$$\",\"parent_id\":\"$HOME_ID\"}" \
  "$base_url/api/folders" | jq -r '.id')
[[ -z "$FOLDER_ID" || "$FOLDER_ID" == "null" ]] && fail "could not create the test folder"

WORK=$(mktemp -d "${TMPDIR:-/tmp}/oxicloud-tus.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

# ── A. Resume after a request that was cut off ────────────────────────────────
#
# 3 MiB of random bytes (zeros would hide a misplaced part: every
# arrangement of zeros is the same file).
SRC="$WORK/src.bin"
head -c 3145728 /dev/urandom > "$SRC"
SIZE=3145728
SRC_SHA=$(sha256sum "$SRC" | cut -d' ' -f1)

curl -s -o /dev/null -D "$WORK/create.h" -X POST "$base_url/api/uploads/tus" \
  -H "$AUTH" -H "$TUS" -H "Upload-Length: $SIZE" \
  -H "Upload-Metadata: filename $(b64 tus-resume.bin),folder_id $(b64 "$FOLDER_ID")"
LOCATION=$(hdr "$WORK/create.h" location)
[[ "$LOCATION" == /api/uploads/tus/* ]] || fail "create: no Location ($(head -1 "$WORK/create.h"))"
UP="$base_url$LOCATION"

# The whole body is offered at 256 KiB/s and the client gives up after
# 3 s, so the connection dies with roughly a quarter of it delivered.
set +e
curl -s -o /dev/null -X PATCH "$UP" -H "$AUTH" -H "$TUS" -H "$OCTETS" \
  -H "Upload-Offset: 0" --limit-rate 262144 --max-time 3 --data-binary "@$SRC"
CURL_RC=$?
set -e
[[ "$CURL_RC" == "28" ]] || fail "the first PATCH was meant to time out (curl 28), got $CURL_RC"

# The server learns of the hang-up a moment after the client; poll.
OFFSET=0
for _ in $(seq 1 40); do
  curl -s -o /dev/null -D "$WORK/head.h" -I "$UP" -H "$AUTH" -H "$TUS"
  OFFSET=$(hdr "$WORK/head.h" upload-offset)
  [[ -n "$OFFSET" && "$OFFSET" -gt 0 ]] && break
  sleep 0.25
done
[[ -n "$OFFSET" && "$OFFSET" -gt 0 ]] || fail "no bytes of the cut-off PATCH were kept (Upload-Offset: ${OFFSET:-none})"
[[ "$OFFSET" -lt "$SIZE" ]] || fail "the cut-off PATCH delivered everything; nothing left to resume"
# The offset must be stable: a second HEAD says the same.
sleep 0.5
curl -s -o /dev/null -D "$WORK/head.h" -I "$UP" -H "$AUTH" -H "$TUS"
[[ "$(hdr "$WORK/head.h" upload-offset)" == "$OFFSET" ]] || fail "Upload-Offset moved after the request ended"
[[ "$(hdr "$WORK/head.h" x-oxicloud-upload-state)" == "active" ]] || fail "upload is not active after the cut-off"
log "cut-off PATCH kept $OFFSET of $SIZE bytes."

# Starting over from 0 is refused, with the offset to use.
CODE=$(curl -s -o /dev/null -D "$WORK/replay.h" -w '%{http_code}' -X PATCH "$UP" \
  -H "$AUTH" -H "$TUS" -H "$OCTETS" -H "Upload-Offset: 0" --data-binary "@$SRC")
[[ "$CODE" == "409" ]] || fail "replay from 0 answered $CODE, expected 409"
[[ "$(hdr "$WORK/replay.h" upload-offset)" == "$OFFSET" ]] || fail "409 did not carry the real Upload-Offset"

# Resume from the reported offset.
tail -c +"$((OFFSET + 1))" "$SRC" > "$WORK/rest.bin"
CODE=$(curl -s -o /dev/null -D "$WORK/resume.h" -w '%{http_code}' -X PATCH "$UP" \
  -H "$AUTH" -H "$TUS" -H "$OCTETS" -H "Upload-Offset: $OFFSET" --data-binary "@$WORK/rest.bin")
[[ "$CODE" == "204" ]] || fail "resume answered $CODE, expected 204"
[[ "$(hdr "$WORK/resume.h" upload-offset)" == "$SIZE" ]] || fail "resume: Upload-Offset is not the full length"
[[ "$(hdr "$WORK/resume.h" x-oxicloud-save-kind)" == "created" ]] || fail "resume: file was not created"
FILE_ID=$(hdr "$WORK/resume.h" x-oxicloud-file-id)
[[ -n "$FILE_ID" ]] || fail "resume: no X-OxiCloud-File-Id"

curl -sf -H "$AUTH" "$base_url/api/files/$FILE_ID" -o "$WORK/got.bin"
GOT_SHA=$(sha256sum "$WORK/got.bin" | cut -d' ' -f1)
[[ "$GOT_SHA" == "$SRC_SHA" ]] || fail "resumed file differs from the source (sha256 $GOT_SHA != $SRC_SHA)"
log "resumed upload is byte-identical to the source."

# ── B. Expiry ────────────────────────────────────────────────────────────────

curl -s -o /dev/null -D "$WORK/create2.h" -X POST "$base_url/api/uploads/tus" \
  -H "$AUTH" -H "$TUS" -H "$OCTETS" -H "Upload-Length: 26" \
  -H "Upload-Metadata: filename $(b64 tus-expired.txt),folder_id $(b64 "$FOLDER_ID")" \
  --data-binary "tus-part-one-"
LOCATION2=$(hdr "$WORK/create2.h" location)
[[ "$LOCATION2" == /api/uploads/tus/* ]] || fail "create (expiry): no Location"
[[ "$(hdr "$WORK/create2.h" upload-offset)" == "13" ]] || fail "create (expiry): first bytes not stored"
UP2="$base_url$LOCATION2"
UP2_ID="${LOCATION2##*/}"
PART_DIR="$STORAGE_PATH/.uploads/tus/$UP2_ID"
[[ -d "$PART_DIR" ]] || fail "expected the upload's bytes under $PART_DIR"

sql "UPDATE storage.resumable_uploads SET expires_at = now() - interval '1 hour' WHERE id = '$UP2_ID'" >/dev/null
[[ "$(sql "SELECT count(*) FROM storage.resumable_uploads WHERE id = '$UP2_ID' AND expires_at < now()")" == "1" ]] \
  || fail "could not age the upload"

# Expired means 410 now, before any cleanup has run.
CODE=$(curl -s -o /dev/null -w '%{http_code}' -I "$UP2" -H "$AUTH" -H "$TUS")
[[ "$CODE" == "410" ]] || fail "HEAD on an expired upload answered $CODE, expected 410"
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X PATCH "$UP2" -H "$AUTH" -H "$TUS" -H "$OCTETS" \
  -H "Upload-Offset: 13" --data-binary "tus-part-two-")
[[ "$CODE" == "410" ]] || fail "PATCH on an expired upload answered $CODE, expected 410"
[[ "$(sql "SELECT upload_offset FROM storage.resumable_uploads WHERE id = '$UP2_ID'")" == "13" ]] \
  || fail "an expired upload accepted bytes"

# The job removes the row and the bytes, and reports a clean run.
RUN=$(curl -sf -X POST -H "$AUTH" "$base_url/api/admin/jobs/resumable_uploads_expiry/trigger")
[[ "$(jq -r '.outcome.outcome' <<<"$RUN")" == "ok" ]] || fail "expiry job did not finish ok: $RUN"
[[ "$(jq -r '.outcome.extra.completed' <<<"$RUN")" == "true" ]] || fail "expiry job did not complete: $RUN"
[[ "$(sql "SELECT count(*) FROM storage.resumable_uploads WHERE id = '$UP2_ID'")" == "0" ]] \
  || fail "the expiry job left the row of an expired upload"
[[ ! -e "$PART_DIR" ]] || fail "the expiry job left the bytes of an expired upload at $PART_DIR"
CODE=$(curl -s -o /dev/null -w '%{http_code}' -I "$UP2" -H "$AUTH" -H "$TUS")
[[ "$CODE" == "404" ]] || fail "HEAD after cleanup answered $CODE, expected 404"

# It took nothing else: the completed upload of part A and its file remain.
[[ "$(sql "SELECT state FROM storage.resumable_uploads WHERE id = '${LOCATION##*/}'")" == "completed" ]] \
  || fail "the expiry job touched a completed, unexpired upload"
curl -sf -o /dev/null -H "$AUTH" "$base_url/api/files/$FILE_ID?metadata=true" \
  || fail "the file of the resumed upload is gone"
[[ "$(curl -sf -H "$AUTH" "$base_url/api/folders/$FOLDER_ID/resources?resource_types=file" \
      | jq '[.items[] | select(.resource.name == "tus-expired.txt")] | length')" == "0" ]] \
  || fail "an expired upload became a file"
log "expired upload: 410 at once, row and bytes removed by the job."

# ── C. An administrator clears expired uploads without waiting for the job ──
# (OpenCloud's `uploads sessions --expired --clean`, as an API.) A live
# upload next to the expired one must be left alone.

mk() { # name → sets LOC
  curl -s -o /dev/null -D "$WORK/c.h" -X POST "$base_url/api/uploads/tus" \
    -H "$AUTH" -H "$TUS" -H "$OCTETS" -H "Upload-Length: 26" \
    -H "Upload-Metadata: filename $(b64 "$1"),folder_id $(b64 "$FOLDER_ID")" \
    --data-binary "tus-part-one-"
  LOC=$(hdr "$WORK/c.h" location)
  [[ "$LOC" == /api/uploads/tus/* ]] || fail "create ($1): no Location"
}
mk tus-admin-expired.txt; OLD_ID="${LOC##*/}"
mk tus-admin-live.txt;    LIVE_ID="${LOC##*/}"
sql "UPDATE storage.resumable_uploads SET expires_at = now() - interval '1 hour' WHERE id = '$OLD_ID'" >/dev/null

LIST=$(curl -sf -H "$AUTH" "$base_url/api/admin/tenant/uploads?expired=true")
[[ "$(jq --arg id "$OLD_ID" '[.items[] | select(.id == $id and .expired == true and .offset == 13)] | length' <<<"$LIST")" == "1" ]] \
  || fail "the expired upload is not in the administrator's expired list: $LIST"
[[ "$(jq --arg id "$LIVE_ID" '[.items[] | select(.id == $id)] | length' <<<"$LIST")" == "0" ]] \
  || fail "a live upload is listed as expired"

CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE -H "$AUTH" "$base_url/api/admin/tenant/uploads")
[[ "$CODE" == "400" ]] || fail "bulk removal without expired=true answered $CODE, expected 400"

CLEARED=$(curl -sf -X DELETE -H "$AUTH" "$base_url/api/admin/tenant/uploads?expired=true")
[[ "$(jq -r '.removed' <<<"$CLEARED")" -ge 1 && "$(jq -r '.failed' <<<"$CLEARED")" == "0" ]] \
  || fail "clearing expired uploads: $CLEARED"
[[ "$(sql "SELECT count(*) FROM storage.resumable_uploads WHERE id = '$OLD_ID'")" == "0" ]] \
  || fail "the administrator's clean left the row of an expired upload"
[[ ! -e "$STORAGE_PATH/.uploads/tus/$OLD_ID" ]] || fail "the administrator's clean left the bytes of an expired upload"
[[ "$(sql "SELECT upload_offset FROM storage.resumable_uploads WHERE id = '$LIVE_ID' AND state = 'active'")" == "13" ]] \
  || fail "the administrator's clean touched a live upload"
[[ -d "$STORAGE_PATH/.uploads/tus/$LIVE_ID" ]] || fail "the administrator's clean removed a live upload's bytes"

CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE -H "$AUTH" "$base_url/api/admin/tenant/uploads/$LIVE_ID")
[[ "$CODE" == "204" ]] || fail "removing one unfinished upload answered $CODE, expected 204"
[[ ! -e "$STORAGE_PATH/.uploads/tus/$LIVE_ID" ]] || fail "removing one upload left its bytes"
log "administrator: expired uploads listed and cleared, live upload untouched until removed by id."

# ── D. Range requests on a file large enough to be streamed ─────────────────
# A video player seeks: it asks for a slice from the middle and for the
# last bytes (where MP4 often keeps its index). Files of 10 MiB and more
# are streamed from their chunks, a different path from the small-file
# one, so this uploads 12 MiB and compares each slice with the source.
BIG="$WORK/big.bin"
BIG_SIZE=12582912
head -c "$BIG_SIZE" /dev/urandom > "$BIG"
curl -s -o /dev/null -D "$WORK/big.h" -X POST "$base_url/api/uploads/tus" \
  -H "$AUTH" -H "$TUS" -H "$OCTETS" -H "Upload-Length: $BIG_SIZE" \
  -H "Upload-Metadata: filename $(b64 tus-range.bin),folder_id $(b64 "$FOLDER_ID")" \
  --data-binary "@$BIG"
BIG_ID=$(hdr "$WORK/big.h" x-oxicloud-file-id)
[[ -n "$BIG_ID" ]] || fail "range: the 12 MiB upload did not complete ($(head -1 "$WORK/big.h"))"

range_check() { # label, Range value, first byte, last byte
  local label="$1" spec="$2" first="$3" last="$4" code
  code=$(curl -s -o "$WORK/slice.bin" -D "$WORK/slice.h" -w '%{http_code}' \
    -H "$AUTH" -H "Range: bytes=$spec" "$base_url/api/files/$BIG_ID")
  [[ "$code" == "206" ]] || fail "range ($label): answered $code, expected 206"
  [[ "$(hdr "$WORK/slice.h" content-range)" == "bytes $first-$last/$BIG_SIZE" ]] \
    || fail "range ($label): Content-Range is '$(hdr "$WORK/slice.h" content-range)', expected 'bytes $first-$last/$BIG_SIZE'"
  [[ "$(hdr "$WORK/slice.h" content-length)" == "$((last - first + 1))" ]] \
    || fail "range ($label): Content-Length is '$(hdr "$WORK/slice.h" content-length)'"
  cmp -s "$WORK/slice.bin" <(tail -c +"$((first + 1))" "$BIG" | head -c "$((last - first + 1))") \
    || fail "range ($label): the bytes differ from the source"
}
range_check middle        "6000000-6999999" 6000000 6999999
range_check "open end"    "12000000-"       12000000 $((BIG_SIZE - 1))
range_check "last bytes"  "-4096"           $((BIG_SIZE - 4096)) $((BIG_SIZE - 1))
[[ "$(hdr "$WORK/slice.h" accept-ranges)" == "bytes" ]] || fail "range: no Accept-Ranges: bytes"
log "range requests on a streamed file: 206, exact Content-Range, bytes identical."

log "OK"
