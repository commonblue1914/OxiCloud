#!/usr/bin/env bash
# =============================================================
# OxiCloud – If-Match on a WebDAV PUT holds until the write
# =============================================================
# Multi-tenant fork, M2 phase E. `If-Match` was checked before the body
# was read and the file written after it, so a save that landed while the
# body was arriving was overwritten unseen: both clients got a 204 and one
# of them lost its work. The check is now part of the UPDATE itself
# (`store_put` in webdav_handler.rs).
#
# Two clients read the same version. The first starts a conditional PUT
# and stops half way through its body; the second saves; the first sends
# the rest. The first must get 412 and the second's content must stand.
# A declarative .hurl file cannot hold a request open.
#
# On the native WebDAV door and on the NextCloud one, which share the code
# but not the route to it.
#
# Called by run.sh; can be run standalone against a running test server:
#   bash tests/api/webdav_if_match_race_check.sh
# =============================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=test.env
source "$SCRIPT_DIR/test.env"

log()  { echo "[if-match-race] $*"; }
fail() { echo $'\e[31m'"[if-match-race] FAIL: $*"$'\e[0m' >&2; exit 1; }

TOKEN=$(curl -sf -X POST "$base_url/api/auth/login" \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$username\",\"password\":\"$password\"}" \
  | jq -r '.access_token')
[[ -z "$TOKEN" || "$TOKEN" == "null" ]] && fail "login failed"
APP=$(curl -sf -X POST "$base_url/api/auth/app-passwords" \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"label":"if-match race"}' | jq -r '.password')

WORK=$(mktemp -d "${TMPDIR:-/tmp}/oxicloud-race.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

race_on() {
  local door="$1" url="$2" etag slow code
  local dav=(curl -s -u "$username:$APP")

  code=$("${dav[@]}" -o /dev/null -w '%{http_code}' -X PUT --data-binary 'both read this' "$url")
  [[ "$code" == 201 ]] || fail "$door: seed PUT answered $code"
  etag=$("${dav[@]}" -I "$url" | grep -i '^etag:' | cut -d' ' -f2 | tr -d '\r')
  [[ -n "$etag" ]] || fail "$door: no ETag"

  rm -f "$WORK/go"
  { printf 'slow client, '
    while [[ ! -e "$WORK/go" ]]; do sleep 0.1; done
    printf 'second half'
  } | "${dav[@]}" -o /dev/null -w '%{http_code}' -T - -H "Expect:" -H "If-Match: $etag" "$url" \
    > "$WORK/slow" &
  slow=$!
  sleep 1   # its precondition has held and its body is half here

  code=$("${dav[@]}" -o /dev/null -w '%{http_code}' -X PUT -H "If-Match: $etag" \
    --data-binary 'fast client' "$url")
  [[ "$code" == 204 ]] || fail "$door: the fast client's PUT answered $code"

  touch "$WORK/go"
  wait "$slow"
  code=$(cat "$WORK/slow")
  [[ "$code" == 412 ]] || fail "$door: the slow client's PUT answered $code, expected 412"
  [[ "$("${dav[@]}" "$url")" == 'fast client' ]] || fail "$door: the fast client's save was lost"

  "${dav[@]}" -o /dev/null -X DELETE "$url"
  log "ok: $door"
}

race_on "/webdav" "$base_url/webdav/if-match-race-$$.txt"
race_on "/remote.php/dav" "$base_url/remote.php/dav/files/$username/nc-if-match-race-$$.txt"
