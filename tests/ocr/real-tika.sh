#!/usr/bin/env bash
# OCR proof against the real Apache Tika images (M3 phase B).
#
#   tests/ocr/real-tika.sh
#
# OPT-IN. Not part of `just api-test` or any default suite: it pulls the
# Tika "full" images (about 600 MB each, Tesseract inside) and runs them
# in Docker. The multi-tenant gate covers the switch, outages and the
# backfill against a stand-in (`fake-tika`); this script proves the
# client reads what real Tika answers, on both generations of its API
# (Tika 3: `X-TIKA:*` keys; Tika 4: `tk:*` keys).
#
# For each image (TIKA_IMAGES):
#   1. a single-tenant server with OXICLOUD_CONTENT_EXTRACTOR=tika, so
#      OCR is on by default (GET /api/admin/tenant/ocr says so);
#   2. two synthetic scans are uploaded: a PNG and a PDF with no text
#      layer (an image only), each with a made-up word nobody types;
#   3. once the worker has read them (their extraction rows say
#      ok/tika-1), searching each word finds its file.
#
# Settings (environment):
#   TIKA_IMAGES   space-separated (default: apache/tika:4.3.0-full apache/tika:3.4.0.0-full)
#   TIKA_PORT     host port for Tika (default 19990)
#   OXICLOUD_BIN  server binary (default target/debug/oxicloud)
#
# Needs: docker, curl, jq, psql, b3sum, hurl, and the debug server:
# cargo build --features dev --bin oxicloud. Uses the API suite's port
# and database, so it cannot run at the same time as tests/api/run.sh.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO_ROOT/tests/common"
# shellcheck source=../api/test.env
source "$REPO_ROOT/tests/api/test.env"
BIN="${OXICLOUD_BIN:-$REPO_ROOT/target/debug/oxicloud}"
[[ -x "$BIN" ]] || { echo "missing $BIN: cargo build --features dev --bin oxicloud"; exit 1; }
for tool in docker curl jq psql b3sum hurl; do
  command -v "$tool" >/dev/null 2>&1 || { echo "missing tool: $tool"; exit 1; }
done
IMAGES="${TIKA_IMAGES:-apache/tika:4.3.0-full apache/tika:3.4.0.0-full}"
TIKA_PORT="${TIKA_PORT:-19990}"
TIKA_NAME="oxicloud-ocr-proof-tika"

WORK=$(mktemp -d /var/tmp/oxicloud-ocr-proof.XXXXXX)
SERVER_PID=""
cleanup() {
  [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
  docker rm -f "$TIKA_NAME" >/dev/null 2>&1 || true
  bash "$COMMON/stop-db.sh" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
log() { echo "[ocr-proof] $*"; }
fail() { echo "[ocr-proof] FAIL: $*" >&2; [[ -f "$WORK/server.log" ]] && tail -5 "$WORK/server.log" | cut -c1-300 >&2; exit 1; }
db() { PGPASSWORD=oxicloud_test psql -h 127.0.0.1 -p 5433 -U oxicloud_test -d oxicloud_test -tAq "$@"; }

PNG_HASH=$(b3sum --no-names "$HERE/fixtures/scan.png")
PDF_HASH=$(b3sum --no-names "$HERE/fixtures/scan.pdf")

for image in $IMAGES; do
  log "── $image"
  docker rm -f "$TIKA_NAME" >/dev/null 2>&1 || true
  docker run -d --name "$TIKA_NAME" -p "127.0.0.1:$TIKA_PORT:9998" "$image" >/dev/null
  for _ in $(seq 1 120); do
    curl -sf "http://127.0.0.1:$TIKA_PORT/version" >/dev/null 2>&1 && break
    sleep 1
  done
  log "$(curl -sf "http://127.0.0.1:$TIKA_PORT/version" || fail "Tika did not start")"

  bash "$COMMON/stop-db.sh" >/dev/null 2>&1 || true
  bash "$COMMON/spawn-db.sh" >"$WORK/db.log" 2>&1 || { tail -20 "$WORK/db.log"; exit 1; }
  rm -rf "$WORK/storage" && mkdir -p "$WORK/storage"
  (
    set -a
    # shellcheck source=../common/server.env
    source "$COMMON/server.env"
    OXICLOUD_SERVER_PORT="${base_url##*:}"
    OXICLOUD_STORAGE_PATH="$WORK/storage"
    OXICLOUD_CONTENT_EXTRACTOR=tika
    OXICLOUD_TIKA_URL="http://127.0.0.1:$TIKA_PORT"
    set +a
    exec "$BIN" --config "$COMMON/server.env"
  ) >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 180); do
    curl -sf "$base_url/ready" >/dev/null 2>&1 && break
    kill -0 "$SERVER_PID" 2>/dev/null || fail "server exited"
    sleep 1
  done
  hurl --variables-file "$REPO_ROOT/tests/api/test.env" --test "$REPO_ROOT/tests/api/setup.hurl" \
    >"$WORK/setup.log" 2>&1 || { cat "$WORK/setup.log"; exit 1; }
  TOKEN=$(curl -sf -X POST "$base_url/api/auth/login" -H "Content-Type: application/json" \
    -d "{\"username\":\"$username\",\"password\":\"$password\"}" | jq -r '.access_token')
  AUTH="Authorization: Bearer $TOKEN"

  # 1. A single-tenant install follows the server setting: on.
  setting=$(curl -sf -H "$AUTH" "$base_url/api/admin/tenant/ocr")
  [[ "$(jq -c . <<<"$setting")" == '{"enabled":true,"available":true}' ]] || fail "setting: $setting"

  # 2. The scans.
  HOME_ID=$(curl -sf -H "$AUTH" "$base_url/api/folders" | jq -r '.[0].id')
  for f in scan.png scan.pdf; do
    curl -sf -o /dev/null -H "$AUTH" -F "folder_id=$HOME_ID" -F "file=@$HERE/fixtures/$f" \
      "$base_url/api/files/upload" || fail "upload $f"
  done

  # 3. Read by Tika, then found by search.
  for hash in "$PNG_HASH" "$PDF_HASH"; do
    state=none
    for _ in $(seq 1 180); do
      state=$(db -c "SELECT coalesce((SELECT status || '/' || extractor FROM storage.blob_extracted_text
                                      WHERE blob_hash = '$hash'), 'none')")
      # A PDF first gets the built-in extractor's "empty" (no text
      # layer), then Tika's verdict replaces it: wait for Tika's.
      [[ "$state" == */tika-1 ]] && break
      sleep 1
    done
    [[ "$state" == ok/tika-1 ]] || fail "extraction of $hash: $state"
  done
  sleep 3 # the index commit follows the extraction rows within one drain
  for pair in quokkacanary:scan.png wombatcanary:scan.pdf; do
    word=${pair%%:*} file=${pair##*:}
    names=$(curl -sf -H "$AUTH" "$base_url/api/search?query=$word" | jq -r '[.items[].resource.name] | join(",")')
    [[ "$names" == "$file" ]] || fail "search $word: got '$names', want '$file'"
    log "   found '$word' in $file"
  done

  kill "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true; SERVER_PID=""
done
log "PASS: real Tika read both scans on: $IMAGES"
