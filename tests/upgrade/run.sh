#!/usr/bin/env bash
# Legacy-upgrade rehearsal: v0.10.1 → this branch, then restore.
#
#   V0101_DIR=/path/to/v0.10.1-checkout V0101_BIN=/path/to/its/oxicloud \
#     tests/upgrade/run.sh
#
# 1. v0.10.1 on a fresh database and storage directory; synthetic users,
#    files (deduplicated, CDC-chunked, empty), folders, a grant and a
#    trashed file (fixture.py populate), checked through its own API.
# 2. Snapshot: row hashes of the data tables, and every blob file on
#    disk with its BLAKE3. Backup: pg_dump + tar of the storage directory.
# 3. Interrupted upgrade: the new server is killed (SIGKILL) while the
#    tenant migration is in flight, held there by a lock another session
#    keeps on one of the tables it alters. Checked: nothing of it is left.
# 4. Resumed upgrade: the new server starts again and completes.
#    Checked: data rows unchanged, everything is the default tenant's,
#    every user has an active membership, every blob file is where it was
#    with the same bytes, and the fixture verifies through the new API.
# 5. Multi-tenant mode on the upgraded data (split roles): the legacy
#    data is the platform tenant's; a new tenant sees none of it.
# 6. Restore: the backup goes back, v0.10.1 starts on it, the snapshot
#    and the fixture match the originals.
#
# Synthetic data only; the database and directory are recreated each run.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
: "${V0101_BIN:?set V0101_BIN to a v0.10.1 oxicloud binary}"
# The server reads its static assets (locales) relative to its working
# directory: run each version from its own checkout.
: "${V0101_DIR:?set V0101_DIR to the v0.10.1 checkout the binary was built from}"
NEW_BIN="$ROOT/target/debug/oxicloud"
ADMIN_URL="${OXI_UPG_PG_ADMIN_URL:-postgres://oxicloud_test:oxicloud_test@127.0.0.1:5433/postgres}"
PG_HOSTPORT="$(echo "$ADMIN_URL" | sed -E 's#^postgres(ql)?://[^@]*@([^/]+)/.*#\2#')"
DB=oxi_upg
PORT="${OXI_UPG_PORT:-8194}"
WORK="${OXI_UPG_WORK:-/var/tmp/oxi-upg}"
BASE="http://127.0.0.1:$PORT"
OWNER_URL="postgres://oxi_upg_owner:oxi_upg_owner@$PG_HOSTPORT/$DB"
APP_URL="postgres://oxi_upg_app:oxi_upg_app@$PG_HOSTPORT/$DB"
TENANT_MIGRATION=20261206000000
DEFAULT_TENANT=00000000-0000-4000-8000-000000000001

admin_sql() { psql "$ADMIN_URL" -v ON_ERROR_STOP=1 -qAt "$@"; }
db_sql() { psql "${ADMIN_URL%/*}/$DB" -v ON_ERROR_STOP=1 -qAt "$@"; }
SERVER_PID=
stop_server() {
  [ -n "$SERVER_PID" ] || return 0
  kill "${1:--TERM}" "$SERVER_PID" 2>/dev/null || true
  wait "$SERVER_PID" 2>/dev/null || true
  SERVER_PID=
}
LOCK_PID=
cleanup() { stop_server; [ -z "$LOCK_PID" ] || kill "$LOCK_PID" 2>/dev/null || true; }
trap cleanup EXIT

# start_server BIN LOG [extra env...]
start_server() {
  local bin="$1" log="$2" dir="$ROOT"; shift 2
  [ "$bin" = "$V0101_BIN" ] && dir="$V0101_DIR"
  (cd "$dir" && exec env -i PATH="$PATH" HOME="$HOME" \
    OXICLOUD_DB_CONNECTION_STRING="$OWNER_URL" \
    OXICLOUD_STORAGE_PATH="$WORK/storage" \
    OXICLOUD_JWT_SECRET=test-secret-do-not-use-in-prod-minimum-32-chars \
    OXICLOUD_SERVER_PORT="$PORT" \
    OXICLOUD_ENABLE_AUTH=true OXICLOUD_ENABLE_TRASH=true \
    OXICLOUD_RATE_LIMIT_LOGIN_MAX=1000 OXICLOUD_RATE_LIMIT_REFRESH_MAX=1000 \
    RUST_LOG="warn,audit=info" "$@" \
    "$bin") >>"$log" 2>&1 &
  SERVER_PID=$!
}
wait_ready() {
  local host="${1:-127.0.0.1}"
  for _ in $(seq 1 180); do
    curl -sf -o /dev/null -H "Host: $host" "$BASE/api/config" && return 0
    kill -0 "$SERVER_PID" 2>/dev/null || { echo "server exited:"; tail -30 "$WORK"/*.log; exit 1; }
    sleep 1
  done
  echo "server not ready"; exit 1
}

# Row hashes of the data tables over the columns v0.10.1 has, minus the
# ones a running server legitimately touches (last-seen stamps, GC
# timestamps). The column list is fixed at the first snapshot, so later
# snapshots hash exactly the same columns.
TABLES="auth.users auth.subject_groups storage.drives storage.folders storage.files
        storage.blobs storage.chunk_manifests storage.role_grants"
snapshot() {
  local out="$1"
  : >"$out"
  for t in $TABLES; do
    local colfile="$WORK/cols.${t}"
    if [ ! -f "$colfile" ]; then
      db_sql -c "SELECT string_agg(quote_ident(column_name), ',' ORDER BY column_name)
                   FROM information_schema.columns
                  WHERE table_schema = split_part('$t', '.', 1)
                    AND table_name = split_part('$t', '.', 2)
                    AND column_name NOT LIKE 'last\_%'
                    AND column_name NOT IN ('updated_at', 'referenced_at', 'orphaned_at',
                                            'tenant_id', 'storage_used_bytes')" >"$colfile"
    fi
    echo "$t $(db_sql -c "SELECT count(*) || ' ' || md5(coalesce(string_agg(r, '|' ORDER BY r), ''))
                            FROM (SELECT ROW($(cat "$colfile"))::text AS r FROM $t) s")" >>"$out"
  done
}
blob_listing() {
  (cd "$WORK/storage" && find . -path ./.tenants -prune -o -type f -name '*.blob' -print \
     | sort | while read -r f; do echo "$f $(b3sum --no-names "$f")"; done)
}

echo "══ 1. legacy v0.10.1 install with synthetic data"
admin_sql <<SQL
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '$DB';
DROP DATABASE IF EXISTS $DB;
DO \$\$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'oxi_upg_owner') THEN
    CREATE ROLE oxi_upg_owner LOGIN PASSWORD 'oxi_upg_owner';
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'oxi_upg_app') THEN
    CREATE ROLE oxi_upg_app LOGIN PASSWORD 'oxi_upg_app';
  END IF;
END \$\$;
CREATE DATABASE $DB OWNER oxi_upg_owner;
SQL
rm -rf "$WORK" && mkdir -p "$WORK/storage"
"$V0101_BIN" --version 2>/dev/null | head -1 || true
start_server "$V0101_BIN" "$WORK/v0101.log"
wait_ready
python3 -I "$HERE/fixture.py" populate "$BASE" "$WORK/manifest.json"
python3 -I "$HERE/fixture.py" verify "$BASE" "$WORK/manifest.json"
stop_server
LEGACY_MIGRATIONS=$(db_sql -c "SELECT count(*) FROM _sqlx_migrations")
echo "   v0.10.1 schema: $LEGACY_MIGRATIONS migrations applied"

echo "══ 2. snapshot and backup"
snapshot "$WORK/before.txt"
blob_listing >"$WORK/blobs-before.txt"
cat "$WORK/before.txt"
echo "   $(wc -l <"$WORK/blobs-before.txt") blob files"
pg_dump -Fc -f "$WORK/backup.dump" "${ADMIN_URL%/*}/$DB"
tar -C "$WORK/storage" -cf "$WORK/storage-backup.tar" .
echo "   backup: $(du -h "$WORK/backup.dump" | cut -f1) dump, $(du -h "$WORK/storage-backup.tar" | cut -f1) storage tar"

echo "══ 3. upgrade interrupted inside the tenant migration"
# Any lock on auth.user_favorites blocks the migration's ALTER TABLE on it,
# with the tenant migration's transaction open. No migration between
# v0.10.1 and it touches that table, so the earlier ones run through.
psql "${ADMIN_URL%/*}/$DB" -qAt -c "BEGIN; LOCK TABLE auth.user_favorites IN ACCESS SHARE MODE;
                                    SELECT pg_sleep(600);" >/dev/null 2>&1 &
LOCK_PID=$!
sleep 1
start_server "$NEW_BIN" "$WORK/new.log"
BLOCKED=
for _ in $(seq 1 240); do
  BLOCKED=$(db_sql -c "SELECT count(*) FROM pg_stat_activity
                        WHERE datname = '$DB' AND wait_event_type = 'Lock'
                          AND query ILIKE '%tenant%'")
  [ "$BLOCKED" != 0 ] && break
  kill -0 "$SERVER_PID" 2>/dev/null || { echo "server exited early"; tail -30 "$WORK/new.log"; exit 1; }
  sleep 0.5
done
test "$BLOCKED" != 0
echo "   tenant migration is in flight (blocked on the lock): kill -9 the server"
stop_server -KILL
kill "$LOCK_PID" 2>/dev/null || true; wait "$LOCK_PID" 2>/dev/null || true; LOCK_PID=
admin_sql -c "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
               WHERE datname = '$DB' AND pid <> pg_backend_pid()" >/dev/null
test "$(db_sql -c "SELECT count(*) FROM _sqlx_migrations WHERE version = $TENANT_MIGRATION")" = 0
test "$(db_sql -c "SELECT to_regclass('auth.tenants') IS NULL")" = t
test "$(db_sql -c "SELECT count(*) FROM information_schema.columns
                    WHERE column_name = 'tenant_id' AND table_schema IN ('auth','storage')")" = 0
PARTIAL=$(db_sql -c "SELECT count(*) FROM _sqlx_migrations")
echo "   ok: killed with $PARTIAL migrations recorded; no trace of the tenant migration"
snapshot "$WORK/interrupted.txt"
diff "$WORK/before.txt" "$WORK/interrupted.txt"
echo "   ok: data rows unchanged by the interrupted run"

echo "══ 4. upgrade resumed"
start_server "$NEW_BIN" "$WORK/new.log"
wait_ready
stop_server
test "$(db_sql -c "SELECT count(*) FROM _sqlx_migrations WHERE version = $TENANT_MIGRATION AND success")" = 1
echo "   migrations: $LEGACY_MIGRATIONS (v0.10.1) → $PARTIAL (interrupted) → $(db_sql -c "SELECT count(*) FROM _sqlx_migrations") (resumed)"
snapshot "$WORK/after.txt"
diff "$WORK/before.txt" "$WORK/after.txt"
echo "   ok: data rows identical to the legacy snapshot"
for t in $TABLES; do
  n=$(db_sql -c "SELECT count(*) FROM $t WHERE tenant_id <> '$DEFAULT_TENANT'")
  test "$n" = 0 || { echo "$t has $n non-default rows"; exit 1; }
done
test "$(db_sql -c "SELECT count(*) FROM auth.users u
                    WHERE NOT EXISTS (SELECT 1 FROM auth.tenant_memberships m
                                       WHERE m.user_id = u.id AND m.tenant_id = u.tenant_id
                                         AND m.state = 'active')")" = 0
echo "   ok: every row is the default tenant's; every user has an active membership"
blob_listing >"$WORK/blobs-after.txt"
diff "$WORK/blobs-before.txt" "$WORK/blobs-after.txt"
while read -r f h; do
  [ "$(basename "$f" .blob)" = "$h" ] || { echo "blob $f content hash $h"; exit 1; }
done <"$WORK/blobs-after.txt"
echo "   ok: $(wc -l <"$WORK/blobs-after.txt") blob files at the same paths, each verifies against its name"
start_server "$NEW_BIN" "$WORK/new.log"
wait_ready
python3 -I "$HERE/fixture.py" verify "$BASE" "$WORK/manifest.json"
stop_server

echo "══ 5. multi-tenant mode on the upgraded data"
start_server "$NEW_BIN" "$WORK/multi.log" \
  OXICLOUD_MULTI_TENANT=true OXICLOUD_DEFAULT_TENANT_HOSTNAMES=legacy.test \
  OXICLOUD_DB_CONNECTION_STRING="$APP_URL" OXICLOUD_DB_MIGRATION_CONNECTION_STRING="$OWNER_URL"
wait_ready legacy.test
python3 -I "$HERE/fixture.py" verify "$BASE" "$WORK/manifest.json" --host legacy.test
ROOT_TOKEN=$(curl -sf -X POST "$BASE/api/auth/login" -H "Host: legacy.test" \
  -H 'Content-Type: application/json' -d '{"username":"root","password":"RootPassword1!"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')
curl -sf -o /dev/null -X POST "$BASE/api/platform/tenants" -H "Host: legacy.test" \
  -H "Authorization: Bearer $ROOT_TOKEN" -H 'Content-Type: application/json' \
  -d '{"slug":"newco","display_name":"NewCo","hostnames":["newco.test"],
       "owner_username":"alice","owner_email":"alice@newco.test","owner_password":"NewcoAlice1!"}'
NEW_TOKEN=$(curl -sf -X POST "$BASE/api/auth/login" -H "Host: newco.test" \
  -H 'Content-Type: application/json' -d '{"username":"alice","password":"NewcoAlice1!"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')
LEGACY_FILE=$(python3 -c 'import json,sys; print(next(f["id"] for f in json.load(open(sys.argv[1]))["files"] if f["owner"]=="alice"))' "$WORK/manifest.json")
test "$(curl -s -o /dev/null -w '%{http_code}' -H "Host: newco.test" -H "Authorization: Bearer $NEW_TOKEN" "$BASE/api/files/$LEGACY_FILE")" = 404
# The legacy password of the same username does not open the new tenant.
test "$(curl -s -o /dev/null -w '%{http_code}' -X POST "$BASE/api/auth/login" -H "Host: newco.test" \
  -H 'Content-Type: application/json' -d '{"username":"alice","password":"AlicePassword1!"}')" != 200
echo "   ok: legacy data serves on legacy.test; tenant newco (its own 'alice') cannot reach it"
stop_server

echo "══ 6. restore the backup and run v0.10.1 again"
admin_sql -c "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '$DB'" >/dev/null
admin_sql -c "DROP DATABASE $DB" -c "CREATE DATABASE $DB OWNER oxi_upg_owner"
pg_restore --no-owner --role=oxi_upg_owner -d "${ADMIN_URL%/*}/$DB" "$WORK/backup.dump"
rm -rf "$WORK/storage" && mkdir -p "$WORK/storage" && tar -C "$WORK/storage" -xf "$WORK/storage-backup.tar"
test "$(db_sql -c "SELECT count(*) FROM _sqlx_migrations")" = "$LEGACY_MIGRATIONS"
snapshot "$WORK/restored.txt"
diff "$WORK/before.txt" "$WORK/restored.txt"
blob_listing | diff "$WORK/blobs-before.txt" -
start_server "$V0101_BIN" "$WORK/restored.log"
wait_ready
python3 -I "$HERE/fixture.py" verify "$BASE" "$WORK/manifest.json"
stop_server
echo "   ok: restored database and storage match the legacy snapshot; v0.10.1 serves them"

echo "PASS: legacy upgrade rehearsal"
