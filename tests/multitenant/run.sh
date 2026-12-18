#!/usr/bin/env bash
# Multi-tenant M1 gate: two tenants on one server, end to end.
#
#   tests/multitenant/run.sh
#
# Creates a FRESH database owned by a migration role, connects the server
# as a separate runtime role (non-owner, no BYPASSRLS, not superuser),
# starts it in multi-tenant mode on a temporary storage directory, and
# runs the Hurl scenarios in order, with the database and on-disk checks
# that Hurl cannot express between them. Synthetic data only; everything
# it creates is dropped or deleted on the next run.
#
# Needs: a built `target/debug/oxicloud` and `target/debug/fake-tika`
# (cargo build --features dev --bin oxicloud --bin fake-tika), hurl, psql,
# b3sum, and a PostgreSQL 15+ superuser connection to create the
# roles and the database:
#   OXI_MT_PG_ADMIN_URL   default postgres://oxicloud_test:oxicloud_test@127.0.0.1:5433/postgres
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
ADMIN_URL="${OXI_MT_PG_ADMIN_URL:-postgres://oxicloud_test:oxicloud_test@127.0.0.1:5433/postgres}"
PG_HOSTPORT="$(echo "$ADMIN_URL" | sed -E 's#^postgres(ql)?://[^@]*@([^/]+)/.*#\2#')"
DB=oxi_mt_gate
PORT="${OXI_MT_PORT:-8193}"
WORK="${OXI_MT_WORK:-/var/tmp/oxi-mt-gate}"
BIN="$ROOT/target/debug/oxicloud"
BASE="http://127.0.0.1:$PORT"
VARS=(--variable "base_url=$BASE" --variable platform_host=platform.test
      --variable a_host=a.test --variable b_host=b.test --variable q_host=q.test
      --variable l_host=l.test)

admin_sql() { psql "$ADMIN_URL" -v ON_ERROR_STOP=1 -qAt "$@"; }
db_sql() { psql "${ADMIN_URL%/*}/$DB" -v ON_ERROR_STOP=1 -qAt "$@"; }

echo "── fresh database, roles and storage"
admin_sql <<SQL
SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '$DB';
DROP DATABASE IF EXISTS $DB;
DO \$\$ BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'oxi_mt_owner') THEN
    CREATE ROLE oxi_mt_owner LOGIN PASSWORD 'oxi_mt_owner';
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'oxi_mt_app') THEN
    CREATE ROLE oxi_mt_app LOGIN PASSWORD 'oxi_mt_app';
  END IF;
END \$\$;
CREATE DATABASE $DB OWNER oxi_mt_owner;
SQL
rm -rf "$WORK" && mkdir -p "$WORK/storage"

# start_server [NAME=value …]: the server under test, with extra settings.
SERVER_PID=
TIKA_PID=
trap 'kill $SERVER_PID $TIKA_PID 2>/dev/null || true' EXIT
# It finds its locales relative to the repository root.
start_server() {
cd "$ROOT"
env -i PATH="$PATH" HOME="$HOME" \
  OXICLOUD_MULTI_TENANT=true \
  OXICLOUD_DEFAULT_TENANT_HOSTNAMES=platform.test \
  OXICLOUD_DB_CONNECTION_STRING="postgres://oxi_mt_app:oxi_mt_app@$PG_HOSTPORT/$DB" \
  OXICLOUD_DB_MIGRATION_CONNECTION_STRING="postgres://oxi_mt_owner:oxi_mt_owner@$PG_HOSTPORT/$DB" \
  OXICLOUD_STORAGE_PATH="$WORK/storage" \
  OXICLOUD_JWT_SECRET=test-secret-do-not-use-in-prod-minimum-32-chars \
  OXICLOUD_SERVER_PORT="$PORT" \
  OXICLOUD_ENABLE_AUTH=true OXICLOUD_ENABLE_TRASH=true \
  OXICLOUD_ENABLE_NEXTCLOUD=true \
  OXICLOUD_RATE_LIMIT_LOGIN_MAX=1000 OXICLOUD_RATE_LIMIT_REFRESH_MAX=1000 \
  RUST_LOG="warn,audit=info" "$@" \
  "$BIN" >>"$WORK/server.log" 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 90); do
  curl -sf -o /dev/null -H "Host: platform.test" "$BASE/api/config" && break
  kill -0 $SERVER_PID 2>/dev/null || { echo "server exited:"; tail -40 "$WORK/server.log"; exit 1; }
  sleep 1
done
cd "$HERE"
}

echo "── start server (multi-tenant, runtime role oxi_mt_app)"
start_server

echo "── 10 two tenants: upload, list, share, download, isolation, disabled surfaces"
hurl --test "${VARS[@]}" 10_two_tenants.hurl

echo "── 12 file versions stay inside their tenant (M2)"
hurl --test "${VARS[@]}" 12_versions.hurl
V1_HASH=$(b3sum --no-names "$HERE/fixtures/versioned-1.txt")
# Every version row carries its file's tenant (the composite FK makes any
# other value impossible; this checks the write path set it at all).
db_sql -c "SELECT count(*) FROM storage.file_versions v JOIN storage.files f ON f.id = v.file_id
           WHERE v.tenant_id <> f.tenant_id" | grep -qx 0
# After A deleted its version and B restored its own, B holds the v2
# content as history (restore turned it into a version) and A holds none.
db_sql -c "SELECT count(*) FROM storage.file_versions v JOIN auth.tenants t ON t.id = v.tenant_id
           WHERE t.slug = 'tenant-a'" | grep -qx 0
db_sql -c "SELECT count(*) FROM storage.file_versions v JOIN auth.tenants t ON t.id = v.tenant_id
           WHERE t.slug = 'tenant-b'" | grep -qx 2
# B's restored v1 is referenced by its file AND its version: one manifest
# in B's tenant with ref_count 2. A's v1 manifest is unreferenced (A's
# version was deleted) and waits for GC: ref_count 0, still B-independent.
db_sql -c "SELECT m.ref_count FROM storage.chunk_manifests m JOIN auth.tenants t ON t.id = m.tenant_id
           WHERE t.slug = 'tenant-b' AND m.file_hash = '$V1_HASH'" | grep -qx 2
db_sql -c "SELECT m.ref_count FROM storage.chunk_manifests m JOIN auth.tenants t ON t.id = m.tenant_id
           WHERE t.slug = 'tenant-a' AND m.file_hash = '$V1_HASH'" | grep -qx 0
echo "   ok: version rows and references are per tenant"

echo "── cookie door: A's session cookie on B's hostname"
A_COOKIE=$(curl -sf -o /dev/null -c - -X POST "$BASE/api/auth/login" -H "Host: a.test" \
  -H 'Content-Type: application/json' -d '{"username":"owner","password":"OwnerPasswordA1!"}' \
  | awk '$6 == "oxicloud_access" {print $7}')
test -n "$A_COOKIE"
code_on() { curl -s -o /dev/null -w '%{http_code}' -H "Host: $1" -H "Cookie: oxicloud_access=$A_COOKIE" "$BASE/api/auth/me"; }
test "$(code_on a.test)" = 200   # control: the cookie works where it was issued
test "$(code_on b.test)" = 401
test "$(code_on platform.test)" = 401
echo "   ok: 200 on a.test, 401 on b.test and platform.test"

TENANT_A=$(db_sql -c "SELECT id FROM auth.tenants WHERE slug = 'tenant-a'")
TENANT_B=$(db_sql -c "SELECT id FROM auth.tenants WHERE slug = 'tenant-b'")
VARS+=(--variable "tenant_a_id=$TENANT_A" --variable "tenant_b_id=$TENANT_B")
SAME_HASH=$(b3sum --no-names "$HERE/fixtures/same.txt")

echo "── storage: identical content is one blob per tenant, in separate namespaces"
db_sql -c "SELECT count(*) FROM storage.blobs WHERE hash = '$SAME_HASH'" | grep -qx 2
for t in "$TENANT_A" "$TENANT_B"; do
  test -f "$WORK/storage/.tenants/$t/.blobs/${SAME_HASH:0:2}/$SAME_HASH.blob"
done
test ! -e "$WORK/storage/.blobs/${SAME_HASH:0:2}/$SAME_HASH.blob"
echo "   ok: $SAME_HASH stored once in each tenant namespace, not in the default one"

echo "── 15 A's cleanup leaves B intact"
hurl --test "${VARS[@]}" 15_cleanup.hurl
# The blob GC keeps unreferenced content for a 1 h grace (TOCTOU guard
# against a concurrent upload of the same bytes), and it works in two
# passes: the first reaps the unreferenced manifest, which orphans the
# blob; the second reaps the orphaned blob. Age only tenant A's rows for
# this hash past the grace before each pass, then run the real job.
A_BLOB="$WORK/storage/.tenants/$TENANT_A/.blobs/${SAME_HASH:0:2}/$SAME_HASH.blob"
for pass in 1 2; do
  db_sql <<SQL
UPDATE storage.chunk_manifests SET referenced_at = now() - interval '2 hours'
 WHERE tenant_id = '$TENANT_A' AND file_hash = '$SAME_HASH' AND ref_count = 0;
UPDATE storage.blobs SET orphaned_at = now() - interval '2 hours'
 WHERE tenant_id = '$TENANT_A' AND hash = '$SAME_HASH' AND ref_count = 0;
SQL
  hurl --test "${VARS[@]}" 16_gc.hurl
  for _ in $(seq 1 20); do   # the trigger returns before the run ends
    if [ "$pass" = 1 ]; then
      [ "$(db_sql -c "SELECT count(*) FROM storage.chunk_manifests
                      WHERE tenant_id = '$TENANT_A' AND file_hash = '$SAME_HASH'")" = 0 ] && break
    else
      [ "$(db_sql -c "SELECT count(*) FROM storage.blobs
                      WHERE tenant_id = '$TENANT_A' AND hash = '$SAME_HASH'")" = 0 ] && break
    fi
    sleep 0.5
  done
done
# GC only records the unlink intent (storage.pending_actions, per tenant);
# backend_reclaim performs it.
db_sql -c "SELECT count(*) FROM storage.pending_actions
           WHERE tenant_id = '$TENANT_A' AND hash = '$SAME_HASH'" | grep -qx 1
db_sql -c "SELECT count(*) FROM storage.pending_actions WHERE tenant_id = '$TENANT_B'" | grep -qx 0
hurl --test "${VARS[@]}" 17_reclaim.hurl
for _ in $(seq 1 20); do [ -e "$A_BLOB" ] || break; sleep 0.5; done
test ! -e "$WORK/storage/.tenants/$TENANT_A/.blobs/${SAME_HASH:0:2}/$SAME_HASH.blob"
test -f "$WORK/storage/.tenants/$TENANT_B/.blobs/${SAME_HASH:0:2}/$SAME_HASH.blob"
test "$(b3sum --no-names "$WORK/storage/.tenants/$TENANT_B/.blobs/${SAME_HASH:0:2}/$SAME_HASH.blob")" = "$SAME_HASH"
echo "   ok: A's blob file is gone, B's is present and verifies"

echo "── 20 revocation of each credential type"
hurl --test "${VARS[@]}" 20_revocation.hurl

echo "── 30 suspended membership"
ALICE_ACCESS=$(curl -sf -X POST "$BASE/api/auth/login" -H "Host: a.test" \
  -H 'Content-Type: application/json' \
  -d '{"username":"alice","password":"AlicePassword1!"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')
curl -sf -o /dev/null -H "Host: a.test" -H "Authorization: Bearer $ALICE_ACCESS" "$BASE/api/auth/me"
db_sql -c "UPDATE auth.tenant_memberships SET state = 'suspended'
           WHERE tenant_id = '$TENANT_A'
             AND user_id = (SELECT id FROM auth.users WHERE username = 'alice' AND tenant_id = '$TENANT_A')"
hurl --test "${VARS[@]}" --variable "alice_access=$ALICE_ACCESS" 30_membership.hurl

echo "── 40 tenant quota and owner departure (M2 phase B)"
hurl --test "${VARS[@]}" 40_tenant_quota_and_departure.hurl
TENANT_Q=$(db_sql -c "SELECT id FROM auth.tenants WHERE slug = 'tenant-q'")
# qb was left deactivated with qs as custodian: one custody record (qb's
# personal root), in Q, and none anywhere else.
db_sql -c "SELECT count(*) FROM storage.owner_departure_grants WHERE tenant_id = '$TENANT_Q'" | grep -qx 1
db_sql -c "SELECT count(*) FROM storage.owner_departure_grants WHERE tenant_id <> '$TENANT_Q'" | grep -qx 0
# The custody grant itself is a row of Q's, on a folder of Q's.
db_sql -c "SELECT count(*) FROM storage.owner_departure_grants o
             JOIN storage.role_grants g ON g.id = o.grant_id
             JOIN storage.folders f ON f.id = o.resource_id
            WHERE o.tenant_id = '$TENANT_Q' AND g.tenant_id = '$TENANT_Q'
              AND f.tenant_id = '$TENANT_Q'" | grep -qx 1
# qa's drive survived qa's delete as an extra drive of qs, in Q.
db_sql -c "SELECT count(*) FROM storage.drives d JOIN storage.folders f ON f.id = d.root_folder_id
            WHERE f.name = 'qa''s files' AND d.default_for_user IS NULL
              AND d.tenant_id = '$TENANT_Q'" | grep -qx 1
# The quota was lifted: no tenant keeps quota counters.
db_sql -c "SELECT count(*) FROM storage.tenant_usage" | grep -qx 0
# Refusals are audited.
grep -q 'tenancy.quota_exceeded' "$WORK/server.log"
grep -q 'user.handover_rejected' "$WORK/server.log"
grep -q 'user.files_handed_over' "$WORK/server.log"
echo "   ok: quota and departure rows are Q's; refusals audited"

echo "── 50 public links and upload-only drops (M2 phase C)"
hurl --test "${VARS[@]}" 50_links_and_drops.hurl
TENANT_L=$(db_sql -c "SELECT id FROM auth.tenants WHERE slug = 'tenant-l'")
DROP_HASH=$(b3sum --no-names "$HERE/fixtures/drop-a.txt")
# Each tenant's links, limits and policy are rows of that tenant.
db_sql -c "SELECT count(*) FROM storage.shares WHERE tenant_id = '$TENANT_A'" | grep -qx 3
db_sql -c "SELECT count(*) FROM storage.shares WHERE tenant_id = '$TENANT_B'" | grep -qx 0
db_sql -c "SELECT count(*) FROM storage.share_drops d JOIN storage.shares s ON s.id = d.share_id
            WHERE d.tenant_id <> s.tenant_id" | grep -qx 0
db_sql -c "SELECT count(*) FROM storage.tenant_link_policies
            WHERE tenant_id IN ('$TENANT_A', '$TENANT_B', '$TENANT_L')" | grep -qx 3
# Provenance: the dropped file is recorded against A's drop, in A, and
# the file row, its recorded link and its blob are all A's.
db_sql -c "SELECT count(*) FROM storage.share_drop_uploads u
             JOIN storage.files f ON f.id = u.file_id
             JOIN storage.shares s ON s.id = u.share_id
            WHERE u.tenant_id = '$TENANT_A' AND f.tenant_id = '$TENANT_A'
              AND s.tenant_id = '$TENANT_A' AND s.permission = 'upload_only'
              AND f.name = 'drop-a.txt' AND u.size_bytes = 30" | grep -qx 1
db_sql -c "SELECT count(*) FROM storage.share_drop_uploads WHERE tenant_id = '$TENANT_B'" | grep -qx 0
# The file was written as the link's creator, into the tenant's own
# blob namespace: the same write path as a member's upload.
db_sql -c "SELECT count(*) FROM storage.files f JOIN auth.users u ON u.id = f.created_by
            WHERE f.name = 'drop-a.txt' AND u.username = 'owner'
              AND u.tenant_id = '$TENANT_A'" | grep -qx 1
test -f "$WORK/storage/.tenants/$TENANT_A/.blobs/${DROP_HASH:0:2}/$DROP_HASH.blob"
test ! -e "$WORK/storage/.tenants/$TENANT_B/.blobs/${DROP_HASH:0:2}/$DROP_HASH.blob"
test ! -e "$WORK/storage/.blobs/${DROP_HASH:0:2}/$DROP_HASH.blob"
# L's refused upload reserved nothing and stored nothing.
db_sql -c "SELECT files_received || ':' || bytes_received FROM storage.share_drops
            WHERE tenant_id = '$TENANT_L'" | grep -qx '1:60'
db_sql -c "SELECT count(*) FROM storage.share_drop_uploads WHERE tenant_id = '$TENANT_L'" | grep -qx 1
# Every refusal was audited with its real reason, though the visitor saw
# the same 404 for all of them.
for needle in   'share.rejected.*tenant_links_disabled'   'share.access_rejected.*token_of_other_tenant'   'share.access_rejected.*unknown_token'   'share.access_rejected.*tenant_links_disabled'   'tenancy.cross_tenant_rejected.*ring_of_other_tenant'   'share.drop_rejected.*quota_exceeded'   'share.drop_received'   'tenancy.link_policy_set'; do
  grep -Eq "$needle" "$WORK/server.log" || { echo "missing audit line: $needle"; exit 1; }
done
# The token is a capability: the log never carries a whole one.
A_TOKENS=$(db_sql -c "SELECT token FROM storage.shares WHERE tenant_id = '$TENANT_A'")
for t in $A_TOKENS; do
  if grep -q "$t" "$WORK/server.log"; then echo "a share token is in the server log"; exit 1; fi
done
echo "   ok: links, limits, provenance and blobs are per tenant; refusals audited"

echo "── 60 resumable uploads (M2 phase D)"
hurl --test "${VARS[@]}" 60_resumable_uploads.hurl
TUS_A_HASH=$(printf 'tus-part-one-tus-part-two-' | b3sum --no-names)
TUS_B_HASH=$(printf 'tus-b-content' | b3sum --no-names)
# Each upload is a row of the tenant it was created in: A has one
# completed and one unfinished, B the same, L (refused) none, and no
# row sits in the platform's own tenant.
db_sql -c "SELECT string_agg(state || ':' || upload_offset, ',' ORDER BY state)
             FROM storage.resumable_uploads WHERE tenant_id = '$TENANT_A'" | grep -qx 'active:13,completed:26'
db_sql -c "SELECT string_agg(state || ':' || upload_offset, ',' ORDER BY state)
             FROM storage.resumable_uploads WHERE tenant_id = '$TENANT_B'" | grep -qx 'active:13,completed:13'
db_sql -c "SELECT count(*) FROM storage.resumable_uploads
            WHERE tenant_id NOT IN ('$TENANT_A', '$TENANT_B')" | grep -qx 0
# The creator is a user of the same tenant (the composite key makes any
# other value impossible; this checks the write path set it at all).
db_sql -c "SELECT count(*) FROM storage.resumable_uploads r JOIN auth.users u ON u.id = r.user_id
            WHERE r.tenant_id <> u.tenant_id" | grep -qx 0
# Unfinished bytes sit inside the tenant's own storage root, never in
# the shared upload directory and never in another tenant's.
A_UNFINISHED=$(db_sql -c "SELECT id FROM storage.resumable_uploads WHERE tenant_id = '$TENANT_A' AND state = 'active'")
B_UNFINISHED=$(db_sql -c "SELECT id FROM storage.resumable_uploads WHERE tenant_id = '$TENANT_B' AND state = 'active'")
test -d "$WORK/storage/.tenants/$TENANT_A/.uploads/tus/$A_UNFINISHED"
test -d "$WORK/storage/.tenants/$TENANT_B/.uploads/tus/$B_UNFINISHED"
test ! -e "$WORK/storage/.tenants/$TENANT_B/.uploads/tus/$A_UNFINISHED"
test ! -e "$WORK/storage/.tenants/$TENANT_A/.uploads/tus/$B_UNFINISHED"
test ! -e "$WORK/storage/.uploads/tus"
# A completed upload leaves no bytes behind in the upload directory.
test "$(ls "$WORK/storage/.tenants/$TENANT_A/.uploads/tus" | wc -l)" = 1
test "$(ls "$WORK/storage/.tenants/$TENANT_B/.uploads/tus" | wc -l)" = 1
# The finished files went through the ordinary write path: each blob is
# in its tenant's namespace only.
test -f "$WORK/storage/.tenants/$TENANT_A/.blobs/${TUS_A_HASH:0:2}/$TUS_A_HASH.blob"
test -f "$WORK/storage/.tenants/$TENANT_B/.blobs/${TUS_B_HASH:0:2}/$TUS_B_HASH.blob"
test ! -e "$WORK/storage/.tenants/$TENANT_B/.blobs/${TUS_A_HASH:0:2}/$TUS_A_HASH.blob"
test ! -e "$WORK/storage/.tenants/$TENANT_A/.blobs/${TUS_B_HASH:0:2}/$TUS_B_HASH.blob"
test ! -e "$WORK/storage/.blobs/${TUS_A_HASH:0:2}/$TUS_A_HASH.blob"
db_sql -c "SELECT count(*) FROM storage.files f
            WHERE f.name = 'tus-mt.txt' AND f.tenant_id IN ('$TENANT_A', '$TENANT_B')" | grep -qx 2
# Every refusal was audited with its real reason, though the caller saw
# the same 404 for the first three.
for needle in \
  'tus.access_rejected.*upload_of_other_tenant' \
  'tus.access_rejected.*unknown_upload' \
  'tus.access_rejected.*not_creator' \
  'tus.create_rejected.*name_taken' \
  'tus.admin_upload_removed' \
  'tus.create_rejected.*base_version_changed' \
  'tus.append_rejected.*checksum_mismatch'; do
  grep -Eq "$needle" "$WORK/server.log" || { echo "missing audit line: $needle"; exit 1; }
done
# The upload A's administrator removed left no row; with the directory
# counts above (one per tenant) that also says its bytes are gone.
db_sql -c "SELECT count(*) FROM storage.resumable_uploads WHERE filename = 'tus-mate.txt'" | grep -qx 0
echo "   ok: upload rows, unfinished bytes and finished blobs are per tenant; refusals audited"

echo "── 61 expiry: A's unfinished upload expires, B's does not"
db_sql -c "UPDATE storage.resumable_uploads SET expires_at = now() - interval '1 hour' WHERE id = '$A_UNFINISHED'"
hurl --test "${VARS[@]}" --variable "a_expired=$A_UNFINISHED" 61_resumable_expiry.hurl
for _ in $(seq 1 40); do   # the trigger may return before every tenant's run ends
  [ "$(db_sql -c "SELECT count(*) FROM storage.resumable_uploads WHERE id = '$A_UNFINISHED'")" = 0 ] \
    && [ ! -e "$WORK/storage/.tenants/$TENANT_A/.uploads/tus/$A_UNFINISHED" ] && break
  sleep 0.5
done
db_sql -c "SELECT count(*) FROM storage.resumable_uploads WHERE id = '$A_UNFINISHED'" | grep -qx 0
test ! -e "$WORK/storage/.tenants/$TENANT_A/.uploads/tus/$A_UNFINISHED"
# B's unfinished upload and A's completed one were not touched.
db_sql -c "SELECT count(*) FROM storage.resumable_uploads WHERE id = '$B_UNFINISHED' AND state = 'active'" | grep -qx 1
test -d "$WORK/storage/.tenants/$TENANT_B/.uploads/tus/$B_UNFINISHED"
db_sql -c "SELECT count(*) FROM storage.resumable_uploads
            WHERE tenant_id = '$TENANT_A' AND state = 'completed'" | grep -qx 1
for needle in 'tus.access_rejected.*expired' "tus.upload_expired.*$A_UNFINISHED"; do
  grep -Eq "$needle" "$WORK/server.log" || { echo "missing audit line: $needle"; exit 1; }
done
if grep -E "tus.upload_expired.*$B_UNFINISHED" "$WORK/server.log"; then echo "B's unexpired upload was removed"; exit 1; fi
echo "   ok: 410 at once; the job removed A's row and bytes and nothing of B's"

echo "── 70 WebDAV and the Nextcloud API (M2 phase E)"
hurl --test "${VARS[@]}" 70_webdav_and_nextcloud.hurl
# App passwords are rows of their user's tenant.
db_sql -c "SELECT count(*) FROM auth.app_passwords p JOIN auth.users u ON u.id = p.user_id
            WHERE p.tenant_id <> u.tenant_id" | grep -qx 0
db_sql -c "SELECT count(DISTINCT tenant_id) FROM auth.app_passwords
            WHERE tenant_id IN ('$TENANT_A', '$TENANT_B', '$TENANT_L')" | grep -qx 3
# The numeric ids clients see were handed out per tenant.
db_sql -c "SELECT count(*) FROM storage.nextcloud_object_ids n JOIN storage.files f ON f.id = n.object_id
            WHERE n.tenant_id <> f.tenant_id" | grep -qx 0
# Chunks of an unfinished upload sit in the tenant's own storage root.
test "$(cat "$WORK/storage/.tenants/$TENANT_A/.uploads/nextcloud/owner/mt-left/1")" = unfinished
test ! -e "$WORK/storage/.tenants/$TENANT_B/.uploads/nextcloud/owner/mt-left"
test ! -e "$WORK/storage/.uploads/nextcloud"
# Nothing of L's refused uploads was stored.
db_sql -c "SELECT count(*) FROM storage.files WHERE name LIKE 'too-big%'" | grep -qx 0
# A password no app password matches is most likely the user's account
# password, typed into a client: no part of it may reach the log.
test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: b.test' -u 'owner:Hunter2Typo!zzz' "$BASE/webdav/")" = 401
for _ in $(seq 1 20); do   # the line is written after the answer
  grep -q 'auth.login_rejected.*unknown_app_password' "$WORK/server.log" && break; sleep 0.1
done
if grep -q 'Hunter2' "$WORK/server.log"; then echo "part of a typed password is in the server log"; exit 1; fi
# Credentials that cannot be read are refusals like any other: logged.
test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: b.test' -H 'Authorization: Basic !!' "$BASE/remote.php/dav/files/owner/")" = 401
test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: b.test' -u 'owner~:x' "$BASE/remote.php/dav/files/owner/")" = 401
# Whoever holds a pairing's poll token can collect its app password. A poll
# the server could not read had its whole body logged.
test "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: b.test' -X POST -d 'tokn=PollSecretZZZ' "$BASE/login/v2/poll")" = 400
sleep 0.5
if grep -q 'PollSecretZZZ' "$WORK/server.log"; then echo "a poll token is in the server log"; exit 1; fi
for needle in \
  'auth.login_rejected.*credential_of_other_tenant' \
  'auth.login_rejected.*unknown_app_password' \
  'auth.login_rejected.*account_deactivated' \
  'app_password.access_rejected.*credential_of_other_tenant' \
  'nc_login_flow.rejected.*flow_of_other_tenant' \
  'nc.object_rejected.*object_of_other_tenant.*versions' \
  'nc.object_rejected.*unknown_object.*versions' \
  'nc.object_rejected.*object_of_other_tenant.*preview' \
  'nc.object_rejected.*object_of_other_tenant.*trashbin' \
  'nc.object_rejected.*unknown_object.*trashbin' \
  'nc.object_rejected.*object_of_other_tenant.*drive_marker' \
  'auth.nc_basic_rejected.*drive_not_accessible' \
  'upload.assembly_rejected.*unknown_session' \
  'upload.assembly_rejected.*size_mismatch' \
  'storage.quota_exceeded.*_quota|tenancy.quota_exceeded.*tenant_quota' \
  'nc.object_rejected.*url_user_mismatch' \
  'auth.nc_basic_rejected.*malformed_header' \
  'auth.nc_basic_rejected.*malformed_username' \
  'tenancy.request_rejected.*destination_on_other_host'; do
  grep -Eq "$needle" "$WORK/server.log" || { echo "missing audit line: $needle"; exit 1; }
done
echo "   ok: credentials, ids and chunks are per tenant; refusals audited"

echo "── 71 WebDAV with every drive at the root, after a restart"
A_APP=$(curl -sf -X POST "$BASE/api/auth/login" -H "Host: a.test" -H 'Content-Type: application/json' \
    -d '{"username":"owner","password":"OwnerPasswordA1!"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])' \
  | xargs -I{} curl -sf -X POST "$BASE/api/auth/app-passwords" -H "Host: a.test" \
    -H "Authorization: Bearer {}" -H 'Content-Type: application/json' -d '{"label":"drive root"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["password"])')
kill $SERVER_PID; wait $SERVER_PID 2>/dev/null || true
start_server OXICLOUD_WEBDAV_DRIVE_LISTING_PREFIX=
hurl --test "${VARS[@]}" --variable "a_app=$A_APP" 71_webdav_drive_root.hurl

echo "── 72 abandoned chunked uploads: A's is two days old, B's is fresh"
A_LEFT="$WORK/storage/.tenants/$TENANT_A/.uploads/nextcloud/owner/mt-left"
touch -d '2 days ago' "$A_LEFT/1" && touch -d '2 days ago' "$A_LEFT"
hurl --test "${VARS[@]}" 72_chunk_session_expiry.hurl
for _ in $(seq 1 40); do [ ! -e "$A_LEFT" ] && break; sleep 0.5; done
test ! -e "$A_LEFT"
test "$(cat "$WORK/storage/.tenants/$TENANT_B/.uploads/nextcloud/owner/mt-live/1")" = 'still going'
grep -Eq 'upload.session_expired.*mt-left' "$WORK/server.log" || { echo "missing audit line: upload.session_expired"; exit 1; }
echo "   ok: the job removed A's chunks and nothing of B's"

echo "── 80 search per tenant (M3 phase A)"
hurl --test "${VARS[@]}" 80_search.hurl
TWIN_HASH=$(b3sum --no-names "$HERE/fixtures/search-twin.txt")
# The identical content was extracted once per tenant, each row its own.
db_sql -c "SELECT string_agg(t.slug || ':' || e.status, ',' ORDER BY t.slug)
             FROM storage.blob_extracted_text e JOIN auth.tenants t ON t.id = e.tenant_id
            WHERE e.blob_hash = '$TWIN_HASH'" | grep -qx 'tenant-a:ok,tenant-b:ok'
# Both tenants' queues were drained by the worker (inside their scopes).
db_sql -c "SELECT count(*) FROM storage.search_index_dirty
            WHERE tenant_id IN ('$TENANT_A', '$TENANT_B')" | grep -qx 0
# The on-disk index is the tenant-aware schema.
test "$(cat "$WORK/storage/.search-index/oxicloud-index.version")" = 3
for needle in 'content search outside a tenant scope' 'Content-index drain failed' \
              'Content-index drain: listing tenants failed'; do
  if grep -q "$needle" "$WORK/server.log"; then echo "server log: $needle"; exit 1; fi
done
echo "   ok: each tenant found only its own files; text cached per tenant"

echo "── 90 OCR through Tika, per tenant (M3 phase B)"
# A stand-in Tika that logs what it is sent (src/bin/fake-tika.rs);
# tests/ocr/real-tika.sh checks the same client against real Tika.
TIKA_BIN="$ROOT/target/debug/fake-tika"
test -x "$TIKA_BIN" || { echo "build it: cargo build --features dev --bin fake-tika"; exit 1; }
TIKA_PORT=${MT_TIKA_PORT:-8199}
TIKA_LOG="$WORK/fake-tika.log"
start_tika() {
  FAKE_TIKA_PORT=$TIKA_PORT FAKE_TIKA_LOG="$TIKA_LOG" "$TIKA_BIN" >>"$WORK/fake-tika.out" 2>&1 &
  TIKA_PID=$!
  for _ in $(seq 1 50); do curl -sf -o /dev/null "http://127.0.0.1:$TIKA_PORT/version" && return; sleep 0.2; done
  echo "fake-tika did not start"; exit 1
}
# wait_for SECONDS SQL EXPECTED: poll the database until the answer is EXPECTED.
wait_for() {
  for _ in $(seq 1 "$1"); do
    [ "$(db_sql -c "$2")" = "$3" ] && return
    sleep 1
  done
  echo "timed out waiting for: $2 = $3 (got $(db_sql -c "$2"))"; exit 1
}
start_tika
kill $SERVER_PID; wait $SERVER_PID 2>/dev/null || true
start_server OXICLOUD_CONTENT_EXTRACTOR=tika OXICLOUD_TIKA_URL="http://127.0.0.1:$TIKA_PORT" \
  OXICLOUD_CONTENT_INDEX_FLUSH_MS=300
hurl --test "${VARS[@]}" 90_ocr_switch.hurl
OCR_A=$(b3sum --no-names "$HERE/fixtures/ocr-a.png")
OCR_TWIN=$(b3sum --no-names "$HERE/fixtures/ocr-twin.png")
OCR_LATE=$(b3sum --no-names "$HERE/fixtures/ocr-late.png")
ocr_row() { # tenant hash -> status/extractor, or nothing
  echo "SELECT coalesce((SELECT status || '/' || extractor FROM storage.blob_extracted_text
                         WHERE tenant_id = '$1' AND blob_hash = '$2'), 'none')"
}
wait_for 60 "$(ocr_row "$TENANT_A" "$OCR_A")" 'ok/tika-1'
wait_for 60 "$(ocr_row "$TENANT_A" "$OCR_TWIN")" 'ok/tika-1'
wait_for 30 "SELECT count(*) FROM storage.search_index_dirty WHERE tenant_id IN ('$TENANT_A', '$TENANT_B')" 0
# B has OCR off: its copy of the picture was never read, and never sent.
test "$(db_sql -c "$(ocr_row "$TENANT_B" "$OCR_TWIN")")" = none
test "$(wc -l < "$TIKA_LOG")" -eq 2
grep -q " $OCR_A\$" "$TIKA_LOG"
grep -q " $OCR_TWIN\$" "$TIKA_LOG"
echo "   ok: only tenant A's two pictures were sent to Tika"
hurl --test "${VARS[@]}" 91_ocr_found.hurl
echo "   ok: A finds text in its pictures; B finds none of it"

echo "── 92 Tika down: the scan is queued again, never recorded as text-less"
kill $TIKA_PID; wait $TIKA_PID 2>/dev/null || true
hurl --test "${VARS[@]}" 92_ocr_outage.hurl
wait_for 30 "SELECT count(*) FROM storage.search_index_dirty d JOIN storage.files f ON f.id = d.file_id
             WHERE f.tenant_id = '$TENANT_A' AND f.name = 'ocr-late.png'
               AND d.attempts >= 1 AND d.not_before > now() - interval '1 hour'" 1
test "$(db_sql -c "$(ocr_row "$TENANT_A" "$OCR_LATE")")" = none
grep -q 'OCR extractor (Tika) unavailable' "$WORK/server.log"
echo "   ok: queued for a retry, nothing recorded"
start_tika
wait_for 120 "$(ocr_row "$TENANT_A" "$OCR_LATE")" 'ok/tika-1'
wait_for 30 "SELECT count(*) FROM storage.search_index_dirty WHERE tenant_id = '$TENANT_A'" 0
hurl --test "${VARS[@]}" 93_ocr_recovered.hurl
echo "   ok: read after Tika came back; B turned OCR on"

echo "── 94 B opted in: its earlier picture is queued and read"
wait_for 60 "$(ocr_row "$TENANT_B" "$OCR_TWIN")" 'ok/tika-1'
db_sql -c "SELECT backfill_queued_at IS NOT NULL FROM storage.tenant_ocr_settings
            WHERE tenant_id = '$TENANT_B'" | grep -qx t
wait_for 30 "SELECT count(*) FROM storage.search_index_dirty WHERE tenant_id = '$TENANT_B'" 0
hurl --test "${VARS[@]}" 94_ocr_backfill.hurl
# Four sends in all: A's two, A's late one (once Tika was back), B's one.
test "$(wc -l < "$TIKA_LOG")" -eq 4
for needle in 'Content-index drain failed' 'OCR backfill failed' \
              'OCR backfill: listing tenants failed'; do
  if grep -q "$needle" "$WORK/server.log"; then echo "server log: $needle"; exit 1; fi
done
echo "   ok: backfill read B's picture; Tika saw 4 files in all"

echo "── server log: no panics, no blob access without a tenant"
# (`! grep` would never fail the script: `set -e` ignores a negated command.)
if grep -E "panicked|blob_access_without_tenant" "$WORK/server.log"; then exit 1; fi
echo "PASS: multi-tenant gate scenarios"
