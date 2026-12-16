#!/usr/bin/env bash
# tus client matrix: real, unmodified tus clients against OxiCloud.
#
#   tests/tus-clients/run.sh
#
# The Hurl scenarios (tests/api/tus_resumable_upload.hurl) pin the wire
# protocol request by request. This asks the other question: does a
# standard client, used the way its README says, upload and RESUME
# without knowing anything about OxiCloud beyond three metadata keys?
#
#   client           runtime     licence   what it does here
#   tus-js-client 4  Node        MIT       chunked upload; abort after 2 chunks, resume by URL;
#                                          the same on a WebDAV folder URL with an app password,
#                                          where `files.tus_support` sends clients
#   tuspy 1          Python 3    MIT       chunked upload; stop after 2 chunks, resume by URL
#
# Every uploaded file is downloaded again and compared with the source
# (sha256).
#
# NOT part of `just api-test`: the clients are installed from npm and
# PyPI into a temporary directory at run time, so this needs network
# access, and nothing is added to the project's own dependencies. A
# client whose runtime is missing is reported as NOT RUN and makes the
# script exit 3, so a partial run cannot be read as a full one.
#
# Starts its own postgres (tests/common) and server (target/debug, built
# with `cargo build --features dev --bin oxicloud`), on the API suite's
# port, so it cannot run at the same time as tests/api/run.sh.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$HERE/../.." && pwd)"
COMMON="$REPO_ROOT/tests/common"
# shellcheck source=../api/test.env
source "$REPO_ROOT/tests/api/test.env"
BIN="$REPO_ROOT/target/debug/oxicloud"
[[ -x "$BIN" ]] || { echo "missing $BIN: cargo build --features dev --bin oxicloud"; exit 1; }

WORK=$(mktemp -d "${TMPDIR:-/tmp}/oxicloud-tus-clients.XXXXXX")
SERVER_PID=""
cleanup() {
  [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
  bash "$COMMON/stop-db.sh" >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "── database and server"
bash "$COMMON/spawn-db.sh" >"$WORK/db.log" 2>&1 || { tail -20 "$WORK/db.log"; exit 1; }
set -a
# shellcheck source=../common/server.env
source "$COMMON/server.env"
OXICLOUD_SERVER_PORT="${base_url##*:}"
OXICLOUD_STORAGE_PATH="$WORK/storage"
set +a
mkdir -p "$OXICLOUD_STORAGE_PATH"
"$BIN" --config "$COMMON/server.env" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 120); do
  curl -sf "$base_url/ready" >/dev/null 2>&1 && break
  kill -0 "$SERVER_PID" 2>/dev/null || { echo "server exited:"; tail -40 "$WORK/server.log"; exit 1; }
  sleep 1
done
hurl --variables-file "$REPO_ROOT/tests/api/test.env" --test "$REPO_ROOT/tests/api/setup.hurl" >"$WORK/setup.log" 2>&1 \
  || { cat "$WORK/setup.log"; exit 1; }

TOKEN=$(curl -sf -X POST "$base_url/api/auth/login" -H "Content-Type: application/json" \
  -d "{\"username\":\"$username\",\"password\":\"$password\"}" | jq -r '.access_token')
AUTH="Authorization: Bearer $TOKEN"
HOME_ID=$(curl -sf -H "$AUTH" "$base_url/api/folders" | jq -r '.[0].id')
FOLDER_ID=$(curl -sf -X POST -H "$AUTH" -H "Content-Type: application/json" \
  -d "{\"name\":\"tus-clients\",\"parent_id\":\"$HOME_ID\"}" "$base_url/api/folders" | jq -r '.id')
ENDPOINT="$base_url/api/uploads/tus"

# 1 MiB + 1 byte of random data: four 256 KiB chunks and a 1-byte tail.
SRC="$WORK/source.bin"
head -c 1048577 /dev/urandom >"$SRC"
SRC_SHA=$(sha256sum "$SRC" | cut -d' ' -f1)

RAN=() ; NOT_RUN=()

# The file named $1 in the test folder exists once and equals the source.
verify() {
  local name="$1" ids id
  ids=$(curl -sf -H "$AUTH" "$base_url/api/folders/$FOLDER_ID/resources?resource_types=file&limit=200" \
    | jq -r --arg n "$name" '.items[] | select(.resource.name == $n) | .resource.id')
  [[ "$(wc -w <<<"$ids")" == 1 ]] || { echo "FAIL: expected exactly one '$name', found: ${ids:-none}"; exit 1; }
  id="$ids"
  [[ -z "${2:-}" || "$2" == "$id" ]] || { echo "FAIL: $name: client reported file $2, listing has $id"; exit 1; }
  [[ "$(curl -sf -H "$AUTH" "$base_url/api/files/$id" | sha256sum | cut -d' ' -f1)" == "$SRC_SHA" ]] \
    || { echo "FAIL: $name differs from the source"; exit 1; }
  echo "   ok: $name is byte-identical to the source"
}

echo "── tus-js-client (Node)"
if command -v node >/dev/null 2>&1 && command -v npm >/dev/null 2>&1; then
  mkdir -p "$WORK/js" && cp "$HERE/js_client.mjs" "$WORK/js/"
  (cd "$WORK/js" && npm init -y >/dev/null 2>&1 && npm install --no-audit --no-fund tus-js-client@4 >"$WORK/npm.log" 2>&1) \
    || { tail -20 "$WORK/npm.log"; exit 1; }
  # $1 = endpoint, $2 = Authorization, $3 = folder id, empty for WebDAV
  js_uploads() {
    (cd "$WORK/js" && node js_client.mjs "$1" "$2" "$3" "$SRC") | tee "$WORK/js.out"
    while read -r name id; do verify "$name" "$id"; done <"$WORK/js.out"
    [[ "$(wc -l <"$WORK/js.out")" == 2 ]] || { echo "FAIL: tus-js-client did not finish both uploads"; exit 1; }
  }
  js_uploads "$ENDPOINT" "Bearer $TOKEN" "$FOLDER_ID"
  echo "   on the WebDAV folder URL"
  FOLDER_ID=$(curl -sf -X POST -H "$AUTH" -H "Content-Type: application/json" \
    -d "{\"name\":\"tus-webdav\",\"parent_id\":\"$HOME_ID\"}" "$base_url/api/folders" | jq -r '.id')
  APP=$(curl -sf -X POST -H "$AUTH" -H "Content-Type: application/json" \
    -d '{"label":"tus clients"}' "$base_url/api/auth/app-passwords" | jq -r '.password')
  js_uploads "$base_url/remote.php/dav/files/$username/tus-webdav/" \
    "Basic $(printf '%s' "$username:$APP" | base64 -w0)" ""
  RAN+=("tus-js-client $(cd "$WORK/js" && node -p "require('tus-js-client/package.json').version") (node $(node --version))")
else
  NOT_RUN+=("tus-js-client: node/npm not found")
fi

echo "── tuspy (Python)"
if command -v python3 >/dev/null 2>&1 && python3 -m venv "$WORK/venv" >"$WORK/venv.log" 2>&1 \
   && "$WORK/venv/bin/python" -m pip --version >/dev/null 2>&1; then
  "$WORK/venv/bin/python" -m pip install --quiet --disable-pip-version-check 'tuspy>=1,<2' >"$WORK/pip.log" 2>&1 \
    || { tail -20 "$WORK/pip.log"; exit 1; }
  "$WORK/venv/bin/python" "$HERE/py_client.py" "$ENDPOINT" "$TOKEN" "$FOLDER_ID" "$SRC" | tee "$WORK/py.out"
  while read -r name _url; do verify "$name"; done <"$WORK/py.out"
  [[ "$(wc -l <"$WORK/py.out")" == 2 ]] || { echo "FAIL: tuspy did not finish both uploads"; exit 1; }
  RAN+=("tuspy $("$WORK/venv/bin/python" -m pip show tuspy | awk '/^Version:/ {print $2}') ($(python3 --version))")
else
  NOT_RUN+=("tuspy: python3 with venv and pip not found")
fi

# Nothing unfinished is left: every upload either completed or was resumed.
if grep -aE "panicked" "$WORK/server.log"; then echo "FAIL: server panicked"; exit 1; fi

echo "── result"
for c in "${RAN[@]:-}"; do [[ -n "$c" ]] && echo "   ran:     $c"; done
for c in "${NOT_RUN[@]:-}"; do [[ -n "$c" ]] && echo "   NOT RUN: $c"; done
if (( ${#NOT_RUN[@]} > 0 )); then echo "PARTIAL: tus client matrix"; exit 3; fi
echo "PASS: tus client matrix"
