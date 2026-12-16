#!/usr/bin/env bash
# Large-file proof: a file bigger than the old 10 GB limit goes through
# the resumable upload door, is interrupted, and comes back identical.
#
#   tests/large-file/run.sh
#
# OPT-IN. Not part of `just api-test` or any default suite: it writes
# about four times LARGE_FILE_GIB to disk (source, unfinished upload,
# stored file, the replacing version) and takes minutes to hours
# depending on the disk. Everything it writes is removed at the end.
#
# What it does, with a synthetic file (AES-CTR keystream: looks random,
# so no chunk dedups or compresses, and it is reproducible) dressed as an
# MP4 the way a camera writes one: `ftyp`, one huge `mdat`, and the `moov`
# index with the creation time at the very END of the file:
#
#   1. tus upload with tuspy in 10 MB chunks (the size OpenCloud's
#      clients use), interrupted twice:
#        a. the CLIENT is killed (SIGKILL) at ~25 % and started again;
#        b. the SERVER is killed (SIGKILL) at ~55 % and started again,
#           the client keeps retrying and resumes at the server's offset.
#   2. the file is downloaded and compared with the source by BLAKE3.
#   3. Range requests on it (middle, open end, last bytes): 206, exact
#      Content-Range, bytes identical to the source.
#   4. a second file of the same size REPLACES it over tus (a new
#      version, the old content kept as a version). Its last request is
#      sent with a 5 s client timeout, so the completion outlives the
#      request, and the result is fetched by asking again.
#   5. the old content is still downloadable as a version, byte-identical.
#   6. the capture date of each video (read from the `moov` atom at its
#      end by the background metadata step) is stored, and the temp
#      directory never held more than a few MiB while that happened: the
#      video is read in ranges from the blob store, not copied out.
#
# Measured and printed: wall time of each upload, time the final request
# waited for the server to assemble and hash the file, and the server's
# peak resident memory (VmHWM of each server process), and the largest
# size the temp directory reached at any moment of the run.
#
# Settings (environment):
#   LARGE_FILE_GIB    size of each file in GiB        (default 12)
#   LARGE_FILE_DIR    working directory on a REAL disk with ~4.5x that
#                     free (default /var/tmp; not /tmp, often RAM)
#   LARGE_FILE_VERSION=0   skip steps 4 and 5 (less disk and time)
#   OXICLOUD_BIN      server binary (default target/debug/oxicloud; the
#                     numbers in the docs were taken with a release build)
#
# Needs: docker (test postgres), python3 with venv (tuspy is installed
# from PyPI into a temporary venv), b3sum, openssl, curl, jq, and the
# debug server: cargo build --features dev --bin oxicloud.
# Uses the API suite's port and database, so it cannot run at the same
# time as tests/api/run.sh.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO_ROOT/tests/common"
# shellcheck source=../api/test.env
source "$REPO_ROOT/tests/api/test.env"
BIN="${OXICLOUD_BIN:-$REPO_ROOT/target/debug/oxicloud}"
[[ -x "$BIN" ]] || { echo "missing $BIN: cargo build --features dev --bin oxicloud"; exit 1; }
for tool in docker python3 b3sum openssl curl jq; do
  command -v "$tool" >/dev/null 2>&1 || { echo "missing tool: $tool"; exit 1; }
done

GIB="${LARGE_FILE_GIB:-12}"
SIZE=$((GIB * 1024 * 1024 * 1024))
WITH_VERSION="${LARGE_FILE_VERSION:-1}"
BASE="${LARGE_FILE_DIR:-/var/tmp}"
NEED_KB=$(( (WITH_VERSION == 1 ? 9 : 7) * GIB * 1024 * 1024 / 2 ))
FREE_KB=$(df -Pk "$BASE" | awk 'NR==2 {print $4}')
(( FREE_KB > NEED_KB )) || { echo "not enough free space under $BASE: need $((NEED_KB / 1048576)) GiB, have $((FREE_KB / 1048576)) GiB"; exit 1; }

WORK=$(mktemp -d "$BASE/oxicloud-large-file.XXXXXX")
SERVER_PID=""
CLIENT_PID=""
PEAK_KB=0
SAMPLER_PID=""
cleanup() {
  [[ -n "$SAMPLER_PID" ]] && kill "$SAMPLER_PID" 2>/dev/null || true
  [[ -n "$CLIENT_PID" ]] && kill -9 "$CLIENT_PID" 2>/dev/null || true
  [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
  bash "$COMMON/stop-db.sh" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
log() { echo "[large-file] $*"; }
fail() { echo "[large-file] FAIL: $*" >&2; [[ -f "$WORK/server.log" ]] && tail -5 "$WORK/server.log" | cut -c1-300 >&2; exit 1; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.1f", b - a }'; }

# Peak resident memory of the running server so far (kB), kept as a max
# across restarts.
note_peak() {
  local kb
  kb=$(awk '/^VmHWM:/ {print $2}' "/proc/$SERVER_PID/status" 2>/dev/null || echo 0)
  (( ${kb:-0} > PEAK_KB )) && PEAK_KB=$kb
  return 0
}

start_server() {
  "$BIN" --config "$COMMON/server.env" >>"$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  for _ in $(seq 1 180); do
    curl -sf "$base_url/ready" >/dev/null 2>&1 && return 0
    kill -0 "$SERVER_PID" 2>/dev/null || fail "server exited"
    sleep 1
  done
  fail "server did not become ready"
}

log "work directory $WORK, file size $GIB GiB"
bash "$COMMON/spawn-db.sh" >"$WORK/db.log" 2>&1 || { tail -20 "$WORK/db.log"; exit 1; }
set -a
# shellcheck source=../common/server.env
source "$COMMON/server.env"
OXICLOUD_SERVER_PORT="${base_url##*:}"
OXICLOUD_STORAGE_PATH="$WORK/storage"
# Its own temp directory, so that what the server puts there can be
# measured. The metadata step used to copy the whole video here; step 6
# pins that it no longer does.
OXICLOUD_TEMP_DIR="$WORK/tmp"
# New accounts get 10 GiB by default, less than this file. An operator
# who wants big videos raises the quota; here: no quota.
OXICLOUD_DEFAULT_ADMIN_QUOTA_BYTES=0
OXICLOUD_DEFAULT_USER_QUOTA_BYTES=0
# This client holds ONE access token for the whole run. Real clients
# refresh theirs (the web app does); the default lifetime is one hour.
OXICLOUD_ACCESS_TOKEN_EXPIRY_SECS=86400
set +a
mkdir -p "$OXICLOUD_STORAGE_PATH" "$OXICLOUD_TEMP_DIR"
# Largest size of the temp directory at any moment (kB), sampled five
# times a second for the whole run. A 12 GiB copy takes many seconds to
# write, so it cannot slip between two samples.
echo 0 >"$WORK/tmp-peak"
(
  peak=0
  while :; do
    kb=$(du -sk "$OXICLOUD_TEMP_DIR" 2>/dev/null | cut -f1)
    if (( ${kb:-0} > peak )); then peak=$kb; echo "$peak" >"$WORK/tmp-peak"; fi
    sleep 0.2
  done
) &
SAMPLER_PID=$!
start_server
hurl --variables-file "$REPO_ROOT/tests/api/test.env" --test "$REPO_ROOT/tests/api/setup.hurl" >"$WORK/setup.log" 2>&1 \
  || { cat "$WORK/setup.log"; exit 1; }
note_peak; IDLE_KB=$(awk '/^VmRSS:/ {print $2}' "/proc/$SERVER_PID/status")

login() {
  TOKEN=$(curl -sf -X POST "$base_url/api/auth/login" -H "Content-Type: application/json" \
    -d "{\"username\":\"$username\",\"password\":\"$password\"}" | jq -r '.access_token')
  AUTH="Authorization: Bearer $TOKEN"
}
login
HOME_ID=$(curl -sf -H "$AUTH" "$base_url/api/folders" | jq -r '.[0].id')
FOLDER_ID=$(curl -sf -X POST -H "$AUTH" -H "Content-Type: application/json" \
  -d "{\"name\":\"large-file\",\"parent_id\":\"$HOME_ID\"}" "$base_url/api/folders" | jq -r '.id')
ENDPOINT="$base_url/api/uploads/tus"

log "installing tuspy into a temporary venv"
python3 -m venv "$WORK/venv" >"$WORK/venv.log" 2>&1 || { cat "$WORK/venv.log"; exit 1; }
"$WORK/venv/bin/python" -m pip install --quiet --disable-pip-version-check 'tuspy>=1,<2' >"$WORK/pip.log" 2>&1 \
  || { tail -20 "$WORK/pip.log"; exit 1; }
PY="$WORK/venv/bin/python"

# $1 = file, $2 = seed, $3 = creation time to write into the video (Unix
# seconds). A keystream, so it is fast to make and never the same twice
# across seeds; then the first 40 and the last 116 bytes are overwritten
# with MP4 atoms, so the size stays exactly $SIZE.
make_source() {
  # `head` closing the pipe ends openssl with SIGPIPE: expected.
  openssl enc -aes-256-ctr -nosalt -pass "pass:$2" -pbkdf2 -iter 1 </dev/zero 2>/dev/null | head -c "$SIZE" >"$1" || true
  [[ "$(stat -c %s "$1")" == "$SIZE" ]] || fail "could not write $1"
  python3 - "$1" "$3" <<'PYEOF' || fail "could not write the video atoms into $1"
import struct, sys
path, created = sys.argv[1], int(sys.argv[2])
def box(kind, body):
    return struct.pack(">I", len(body) + 8) + kind + body
t = created + 2082844800  # MP4 counts from 1904
mvhd = struct.pack(">IIIIIIH10x", 0, t, t, 1000, 60000, 0x00010000, 0x0100)
mvhd += struct.pack(">9I", 0x00010000, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000)
mvhd += bytes(24) + struct.pack(">I", 2)
moov = box(b"moov", box(b"mvhd", mvhd))
ftyp = box(b"ftyp", b"isom" + struct.pack(">I", 0x200) + b"isommp42")
with open(path, "r+b") as f:
    size = f.seek(0, 2)
    # One mdat with a 64-bit size, from the end of ftyp to the start of moov.
    mdat = struct.pack(">I4sQ", 1, b"mdat", size - len(ftyp) - len(moov))
    f.seek(0); f.write(ftyp + mdat)
    f.seek(size - len(moov)); f.write(moov)
PYEOF
}
# The background metadata step has stored the capture date $2 for the
# content with BLAKE3 $1 (asked of the database: the photos timeline
# sorts by this column).
CREATED_1=1623760200   # 2021-06-15T12:30:00Z
CREATED_2=1655296200   # 2022-06-15T12:30:00Z
wait_for_capture_date() {
  local got=""
  for _ in $(seq 1 600); do
    got=$(docker compose -f "$COMMON/docker-compose.test.yml" exec -T postgres-test       psql -U oxicloud_test -d oxicloud_test -At       -c "SELECT extract(epoch FROM created_at)::bigint FROM storage.content_metadata WHERE source_hash = '$1'" 2>/dev/null || true)
    [[ "$got" == "$2" ]] && return 0
    note_peak
    sleep 0.5
  done
  fail "no capture date stored for $1 (wanted $2, got '${got}')"
}
log "writing the source file"
SRC="$WORK/video-1.bin"
make_source "$SRC" "oxicloud-large-file-1" "$CREATED_1"
SRC_B3=$(b3sum --no-names "$SRC")

# Wait until the client's reported offset passes $1 percent.
wait_for_percent() {
  local want=$(( SIZE / 100 * $1 )) have
  for _ in $(seq 1 100000); do
    have=$(cat "$STATE/offset" 2>/dev/null || echo 0)
    (( ${have:-0} >= want )) && return 0
    kill -0 "$CLIENT_PID" 2>/dev/null || fail "the client exited before $1 %: $(cat "$STATE/client.err" 2>/dev/null | tail -3)"
    note_peak
    sleep 0.2
  done
  fail "the upload never reached $1 %"
}
start_client() { # extra args
  "$PY" "$HERE/client.py" "$ENDPOINT" "$TOKEN" "$SRC_NOW" "$STATE" "$META" "$@" \
    >"$STATE/client.out" 2>>"$STATE/client.err" &
  CLIENT_PID=$!
}

# ── 1. Upload, interrupted twice ─────────────────────────────────────────────
STATE="$WORK/state-1"; mkdir -p "$STATE"
SRC_NOW="$SRC"
META=$(jq -nc --arg f "$FOLDER_ID" '{filename: "big-video.mp4", filetype: "video/mp4", folder_id: $f}')
T_UPLOAD=$(now)
start_client
wait_for_percent 25
kill -9 "$CLIENT_PID"; wait "$CLIENT_PID" 2>/dev/null || true
CUT1=$(cat "$STATE/offset")
log "interruption 1: client killed at offset $CUT1"
SERVER_SAYS=$(curl -s -I -H "$AUTH" -H "Tus-Resumable: 1.0.0" "$(cat "$STATE/url")" | awk 'tolower($1)=="upload-offset:" {print $2}' | tr -d '\r')
(( SERVER_SAYS >= CUT1 )) || fail "the server holds $SERVER_SAYS, less than the $CUT1 the client was told"
start_client
wait_for_percent 55
note_peak
kill -9 "$SERVER_PID"; wait "$SERVER_PID" 2>/dev/null || true
CUT2=$(cat "$STATE/offset")
log "interruption 2: server killed at offset $CUT2 (client keeps retrying)"
sleep 3
start_server
wait "$CLIENT_PID" || fail "the client failed: $(tail -5 "$STATE/client.err")"
CLIENT_PID=""
UPLOAD_SECS=$(since "$T_UPLOAD")
R1=$(cat "$STATE/client.out")
FILE_ID=$(jq -r '.file_id' <<<"$R1")
[[ -n "$FILE_ID" && "$FILE_ID" != "null" ]] || fail "no file id: $R1"
RESUMED_AT=$(jq -r '.resumed_at[-1]' <<<"$R1")
(( RESUMED_AT >= CUT2 )) || fail "after the restart the server reported offset $RESUMED_AT, below the $CUT2 it had acknowledged"
COMPLETE_SECS=$(jq -r '.final_request_seconds' <<<"$R1")
MEDIAN_CHUNK=$(jq -r '.median_chunk_seconds' <<<"$R1")
note_peak
log "upload done in ${UPLOAD_SECS}s (both interruptions included); final request ${COMPLETE_SECS}s; median 10 MB chunk ${MEDIAN_CHUNK}s"

# ── 2. Download and compare ──────────────────────────────────────────────────
T=$(now)
GOT_B3=$(curl -sf -H "$AUTH" "$base_url/api/files/$FILE_ID" | b3sum --no-names)
DOWNLOAD_SECS=$(since "$T")
[[ "$GOT_B3" == "$SRC_B3" ]] || fail "the downloaded file differs from the source (BLAKE3 $GOT_B3 != $SRC_B3)"
note_peak
log "download is byte-identical (BLAKE3 $SRC_B3), ${DOWNLOAD_SECS}s"
T=$(now)
wait_for_capture_date "$SRC_B3" "$CREATED_1"
log "capture date read from the moov atom at the end of the file and stored (waited $(since "$T")s more); temp directory peak so far $(cat "$WORK/tmp-peak") kB"

# ── 3. Range requests ────────────────────────────────────────────────────────
range_check() { # label, Range value, first, last
  local label="$1" spec="$2" first="$3" last="$4" code t
  t=$(now)
  code=$(curl -s -o "$WORK/slice.bin" -D "$WORK/slice.h" -w '%{http_code}' \
    -H "$AUTH" -H "Range: bytes=$spec" "$base_url/api/files/$FILE_ID")
  [[ "$code" == "206" ]] || fail "range ($label): answered $code, expected 206"
  local cr
  cr=$(grep -i '^content-range:' "$WORK/slice.h" | cut -d' ' -f2- | tr -d '\r')
  [[ "$cr" == "bytes $first-$last/$SIZE" ]] || fail "range ($label): Content-Range '$cr', expected 'bytes $first-$last/$SIZE'"
  cmp -s "$WORK/slice.bin" <(tail -c +"$((first + 1))" "$SRC" | head -c "$((last - first + 1))") \
    || fail "range ($label): the bytes differ from the source"
  log "range $label: 206, $((last - first + 1)) bytes identical, $(since "$t")s"
}
MID=$((SIZE / 2))
range_check "middle"     "$MID-$((MID + 8388607))"  "$MID" "$((MID + 8388607))"
range_check "open end"   "$((SIZE - 5000000))-"     "$((SIZE - 5000000))" "$((SIZE - 1))"
range_check "last bytes" "-65536"                   "$((SIZE - 65536))" "$((SIZE - 1))"
rm -f "$WORK/slice.bin"

VERSION_NOTE="skipped (LARGE_FILE_VERSION=0)"
if [[ "$WITH_VERSION" == "1" ]]; then
  # ── 4. Replace it: a new version, completion cut by a client timeout ───────
  rm -f "$SRC"
  SRC2="$WORK/video-2.bin"
  log "writing the replacing file"
  make_source "$SRC2" "oxicloud-large-file-2" "$CREATED_2"
  SRC2_B3=$(b3sum --no-names "$SRC2")
  login
  STATE="$WORK/state-2"; mkdir -p "$STATE"
  SRC_NOW="$SRC2"
  # No on_conflict: the default is "replace", as in OpenCloud.
  T=$(now)
  start_client --final-timeout 5
  wait "$CLIENT_PID" || fail "the replacing upload failed: $(tail -5 "$STATE/client.err")"
  CLIENT_PID=""
  REPLACE_SECS=$(since "$T")
  R2=$(cat "$STATE/client.out")
  [[ "$(jq -r '.file_id' <<<"$R2")" == "$FILE_ID" ]] || fail "the replacing upload made another file: $R2"
  note_peak
  [[ "$(curl -sf -H "$AUTH" "$base_url/api/files/$FILE_ID" | b3sum --no-names)" == "$SRC2_B3" ]] \
    || fail "after the replace the file is not the new content"

  # ── 5. The old content is a version ────────────────────────────────────────
  VERSIONS=$(curl -sf -H "$AUTH" "$base_url/api/files/$FILE_ID/versions")
  VERSION_ID=$(jq -r '.[0].id' <<<"$VERSIONS")
  [[ -n "$VERSION_ID" && "$VERSION_ID" != "null" ]] || fail "no version after the replace: $VERSIONS"
  [[ "$(curl -sf -H "$AUTH" "$base_url/api/files/$FILE_ID/versions/$VERSION_ID/content" | b3sum --no-names)" == "$SRC_B3" ]] \
    || fail "the kept version is not the old content"
  note_peak
  wait_for_capture_date "$SRC2_B3" "$CREATED_2"
  VERSION_NOTE="replace ${REPLACE_SECS}s; final request cut after $(jq -r '.final_request_seconds' <<<"$R2")s in total, result fetched by asking $(jq -r '.asked_again_after_timeout' <<<"$R2") more time(s); old content kept as a version, byte-identical"
fi

USED=$(du -sk "$OXICLOUD_STORAGE_PATH" | cut -f1)
LEFT=$(find "$OXICLOUD_STORAGE_PATH/.uploads/tus" -mindepth 1 -maxdepth 1 2>/dev/null | wc -l)
TMP_LEFT=$(find "$OXICLOUD_TEMP_DIR" -type f 2>/dev/null | wc -l)
kill "$SAMPLER_PID" 2>/dev/null || true; SAMPLER_PID=""
TMP_PEAK_KB=$(cat "$WORK/tmp-peak")
# The bound: 64 MiB, whatever the file size. A copy of the video would be
# $GIB GiB.
(( TMP_PEAK_KB <= 65536 )) || fail "the temp directory grew to $((TMP_PEAK_KB / 1024)) MiB during the run: something copied the file there"
if grep -a "panicked" "$WORK/server.log"; then fail "server panicked"; fi

echo "── result"
echo "   file size:                 $GIB GiB ($SIZE bytes), 10 MB chunks, tuspy $("$PY" -m pip show tuspy | awk '/^Version:/ {print $2}')"
echo "   upload wall time:          ${UPLOAD_SECS}s (client killed at $CUT1, server killed at $CUT2, resumed at $RESUMED_AT)"
echo "   final request (assembly + hashing): ${COMPLETE_SECS}s; median chunk ${MEDIAN_CHUNK}s"
echo "   download + BLAKE3:         ${DOWNLOAD_SECS}s, identical"
echo "   server memory:             idle $((IDLE_KB / 1024)) MiB, peak $((PEAK_KB / 1024)) MiB (VmHWM, max over server processes)"
echo "   version:                   $VERSION_NOTE"
echo "   capture date:              read from the end of each video and stored; temp directory peak ${TMP_PEAK_KB} kB (bound 65536 kB)"
echo "   storage used at the end:   $((USED / 1048576)) GiB; unfinished upload directories left: $LEFT; files left in the temp dir: $TMP_LEFT"
echo "PASS: large file"
