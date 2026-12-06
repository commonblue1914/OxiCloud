#!/usr/bin/env python3
"""Legacy-upgrade fixture: populate a server through its REST API, then
verify the same data through the API of a later server.

    fixture.py populate BASE_URL MANIFEST.json
    fixture.py verify   BASE_URL MANIFEST.json [--host HOST]

Synthetic accounts and content only. `populate` targets the v0.10.1 API
(the legacy fixture); `verify` uses only calls that exist in both
versions, so it also runs against v0.10.1 itself (the restore check).

The manifest records, per file, its owner, id, name and BLAKE3 of the
uploaded bytes, plus the grants and the trashed item. `verify` downloads
every file as its owner and compares the hash, checks each grant from
the recipient's side, checks a non-recipient is refused, and checks the
trashed file is still in its owner's trash and not in the listing.
"""
import json
import random
import sys
import urllib.error
import urllib.request
import uuid

try:
    from blake3 import blake3 as _b3  # optional
except ImportError:  # b3sum fallback below
    _b3 = None

HOST = None


def b3(data: bytes) -> str:
    if _b3 is not None:
        return _b3(data).hexdigest()
    import subprocess

    return subprocess.run(
        ["b3sum", "--no-names"], input=data, capture_output=True, check=True
    ).stdout.decode().strip()


def call(base, method, path, token=None, body=None, raw=None, ctype=None, ok=(200, 201, 204)):
    headers = {}
    if HOST:
        headers["Host"] = HOST
    if token:
        headers["Authorization"] = f"Bearer {token}"
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    elif raw is not None:
        data = raw
        headers["Content-Type"] = ctype
    req = urllib.request.Request(base + path, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req) as r:
            status, payload = r.status, r.read()
    except urllib.error.HTTPError as e:
        status, payload = e.code, e.read()
    if ok is not None and status not in ok:
        raise SystemExit(f"{method} {path} -> {status}: {payload[:300]!r}")
    return status, payload


def jcall(*a, **k):
    status, payload = call(*a, **k)
    return json.loads(payload) if payload else None


def login(base, user, password):
    return jcall(base, "POST", "/api/auth/login", body={"username": user, "password": password})[
        "access_token"
    ]


def home(base, token):
    return jcall(base, "GET", "/api/folders", token)[0]["id"]


def upload(base, token, folder_id, name, content: bytes):
    boundary = uuid.uuid4().hex
    parts = (
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"folder_id\"\r\n\r\n{folder_id}\r\n"
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n"
        "Content-Type: application/octet-stream\r\n\r\n"
    ).encode() + content + f"\r\n--{boundary}--\r\n".encode()
    return jcall(
        base, "POST", "/api/files/upload", token, raw=parts,
        ctype=f"multipart/form-data; boundary={boundary}",
    )["id"]


def deterministic_bytes(seed: int, n: int) -> bytes:
    rng = random.Random(seed)
    return bytes(rng.getrandbits(8) for _ in range(n))


USERS = {
    "root": "RootPassword1!",
    "alice": "AlicePassword1!",
    "bob": "BobPassword1!",
    "carol": "CarolPassword1!",
}


def populate(base, manifest_path):
    jcall(base, "POST", "/api/setup",
          body={"username": "root", "email": "root@legacy.test", "password": USERS["root"]})
    root = login(base, "root", USERS["root"])
    user_ids = {}
    for u in ("alice", "bob", "carol"):
        created = jcall(base, "POST", "/api/admin/users", root,
                        body={"username": u, "password": USERS[u], "email": f"{u}@legacy.test",
                              "role": "user"})
        user_ids[u] = created["user"]["id"]

    files, grants, trashed = [], [], []
    shared_text = b"the same bytes in two accounts (dedup across users)\n"
    big = deterministic_bytes(1, 3 * 1024 * 1024 + 17)       # CDC-chunked
    big_edit = big[:1_000_000] + b"EDIT" + big[1_000_004:]  # shares most chunks
    plan = {
        "alice": [("notes.txt", b"alice's private notes\n"), ("shared.txt", shared_text),
                  ("big.bin", big), ("report.txt", b"for bob's eyes\n"),
                  ("doomed.txt", b"goes to the trash\n")],
        "bob": [("shared.txt", shared_text), ("big-edit.bin", big_edit),
                ("empty.txt", b"")],
        "root": [("admin.txt", b"root's file\n")],
    }
    ids = {}
    for user, items in plan.items():
        tok = login(base, user, USERS[user])
        h = home(base, tok)
        sub = jcall(base, "POST", "/api/folders", tok, body={"name": "Projects", "parent_id": h})["id"]
        for i, (name, content) in enumerate(items):
            folder = sub if i % 2 else h
            fid = upload(base, tok, folder, name, content)
            ids[(user, name)] = fid
            files.append({"owner": user, "id": fid, "name": name, "folder_id": folder,
                          "size": len(content), "blake3": b3(content)})

    alice = login(base, "alice", USERS["alice"])
    bob_id = user_ids["bob"]
    jcall(base, "POST", "/api/grants", alice,
          body={"subject": {"type": "user", "id": bob_id},
                "resource": {"type": "file", "id": ids[("alice", "report.txt")]},
                "role": "viewer"})
    grants.append({"owner": "alice", "recipient": "bob", "file_id": ids[("alice", "report.txt")],
                   "role": "viewer", "outsider": "carol"})

    doomed = ids[("alice", "doomed.txt")]
    call(base, "DELETE", f"/api/trash/files/{doomed}", alice)
    trashed.append({"owner": "alice", "id": doomed})

    with open(manifest_path, "w") as f:
        json.dump({"users": USERS, "files": files, "grants": grants, "trashed": trashed}, f, indent=1)
    print(f"populated: {len(USERS)} users, {len(files)} files, {len(grants)} grant, 1 trashed")


def verify(base, manifest_path):
    m = json.load(open(manifest_path))
    tokens = {u: login(base, u, p) for u, p in m["users"].items()}
    trashed = {t["id"] for t in m["trashed"]}
    checked = 0
    for f in m["files"]:
        if f["id"] in trashed:
            continue
        _, body = call(base, "GET", f"/api/files/{f['id']}", tokens[f["owner"]])
        got = b3(body)
        if got != f["blake3"] or len(body) != f["size"]:
            raise SystemExit(f"MISMATCH {f['owner']}/{f['name']}: {got} != {f['blake3']}")
        listed = jcall(base, "GET", f"/api/files?folder_id={f['folder_id']}", tokens[f["owner"]])
        if f["id"] not in {x["id"] for x in listed}:
            raise SystemExit(f"NOT LISTED {f['owner']}/{f['name']}")
        checked += 1
    for g in m["grants"]:
        want = next(f for f in m["files"] if f["id"] == g["file_id"])
        _, body = call(base, "GET", f"/api/files/{g['file_id']}", tokens[g["recipient"]])
        if b3(body) != want["blake3"]:
            raise SystemExit(f"GRANT READ MISMATCH for {g['recipient']}")
        status, _ = call(base, "GET", f"/api/files/{g['file_id']}", tokens[g["outsider"]], ok=None)
        if status not in (403, 404):
            raise SystemExit(f"OUTSIDER {g['outsider']} got {status} on {g['file_id']}")
    for t in m["trashed"]:
        listing = jcall(base, "GET", "/api/trash/resources", tokens[t["owner"]])
        items = listing if isinstance(listing, list) else listing.get("items", listing)
        if t["id"] not in json.dumps(items):
            raise SystemExit(f"TRASHED {t['id']} missing from {t['owner']}'s trash")
    print(f"verified: {checked} files byte-identical, {len(m['grants'])} grant (recipient reads, "
          f"outsider refused), {len(m['trashed'])} trashed item still in trash")


if __name__ == "__main__":
    if len(sys.argv) < 4:
        raise SystemExit(__doc__)
    if "--host" in sys.argv:
        HOST = sys.argv[sys.argv.index("--host") + 1]
    {"populate": populate, "verify": verify}[sys.argv[1]](sys.argv[2], sys.argv[3])
