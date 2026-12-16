"""Large-file tus client for tests/large-file/run.sh (tuspy, 10 MB chunks).

    python client.py <endpoint> <token> <source> <state dir> <metadata json>
                     [--final-timeout SECONDS]

Uploads <source> to OxiCloud's /api/uploads/tus and survives being
killed and the server going away:

* the upload URL is written to <state dir>/url after the first chunk, so
  a new process started with the same state dir resumes that upload;
* a failed chunk (connection refused, reset, 5xx) is retried after a
  pause, asking the server for its offset first (a fresh tuspy uploader
  built from the URL does the HEAD);
* the current offset goes to <state dir>/offset after every chunk, for
  the shell to decide when to interrupt.

`--final-timeout` sends the LAST chunk with a short client timeout, the
way an impatient client or a reverse proxy would cut a long completion.
The upload is then finished by asking again: an empty PATCH at the final
offset, repeated while the server answers 423 (still completing).

Prints one JSON object when the server has stored the file.
"""
import argparse
import json
import os
import sys
import time

import requests
from tusclient import client
from tusclient.exceptions import TusCommunicationError, TusUploadFailed

CHUNK = 10_000_000  # the piece size OpenCloud's clients use
TUS = {"Tus-Resumable": "1.0.0"}

parser = argparse.ArgumentParser()
parser.add_argument("endpoint")
parser.add_argument("token")
parser.add_argument("source")
parser.add_argument("state")
parser.add_argument("metadata")
parser.add_argument("--final-timeout", type=float, default=None)
args = parser.parse_args()

auth = {"Authorization": f"Bearer {args.token}"}
size = os.path.getsize(args.source)
url_file = os.path.join(args.state, "url")
offset_file = os.path.join(args.state, "offset")
tus = client.TusClient(args.endpoint, headers=auth)


def note_offset(offset):
    with open(offset_file + ".tmp", "w") as f:
        f.write(str(offset))
    os.replace(offset_file + ".tmp", offset_file)


def uploader():
    """A tuspy uploader on the remembered URL, or on a new upload."""
    url = open(url_file).read().strip() if os.path.exists(url_file) else None
    up = tus.uploader(
        args.source, chunk_size=CHUNK, url=url, metadata=json.loads(args.metadata)
    )
    return up


def remember(up):
    """tuspy creates the upload with its first chunk: note the URL then."""
    if up.url and not os.path.exists(url_file):
        with open(url_file + ".tmp", "w") as f:
            f.write(up.url)
        os.replace(url_file + ".tmp", url_file)


def head(url):
    r = requests.head(url, headers={**auth, **TUS}, timeout=60)
    return r.status_code, r.headers


def finish_by_asking(url):
    """The last answer was lost: ask until the server says it is stored."""
    asked = 0
    while True:
        asked += 1
        r = requests.patch(
            url,
            data=b"",
            headers={
                **auth,
                **TUS,
                "Upload-Offset": str(size),
                "Content-Type": "application/offset+octet-stream",
            },
            timeout=600,
        )
        if r.status_code == 423:  # still completing
            time.sleep(1)
            continue
        if r.status_code == 204 and r.headers.get("X-OxiCloud-Upload-State") == "completed":
            return asked, r.headers
        sys.exit(f"asking for the result answered {r.status_code}: {r.text[:300]}")


failures = 0
resumed_at = []
chunk_seconds = []
final_seconds = None
retries_after_timeout = 0
started = time.monotonic()
up = None
done_headers = None

while done_headers is None:
    try:
        if up is None:
            up = uploader()
            resumed_at.append(up.offset)
            note_offset(up.offset)
        if up.offset >= size:
            # Every byte is there; only the result is missing.
            t0 = time.monotonic()
            retries_after_timeout, done_headers = finish_by_asking(up.url)
            final_seconds = (final_seconds or 0) + (time.monotonic() - t0)
            break
        last = up.offset + CHUNK >= size
        t0 = time.monotonic()
        if last and args.final_timeout is not None:
            with open(args.source, "rb") as f:
                f.seek(up.offset)
                body = f.read(size - up.offset)
            try:
                r = requests.patch(
                    up.url,
                    data=body,
                    headers={
                        **auth,
                        **TUS,
                        "Upload-Offset": str(up.offset),
                        "Content-Type": "application/offset+octet-stream",
                    },
                    timeout=args.final_timeout,
                )
                # Completed inside the timeout after all.
                if r.status_code != 204:
                    sys.exit(f"final PATCH answered {r.status_code}: {r.text[:300]}")
                done_headers = r.headers
                final_seconds = time.monotonic() - t0
            except requests.exceptions.ReadTimeout:
                final_seconds = time.monotonic() - t0
                up = None  # HEAD again, then finish_by_asking
            continue
        up.upload_chunk()
        remember(up)
        took = time.monotonic() - t0
        failures = 0
        note_offset(up.offset)
        if last:
            final_seconds = took
            status, headers = head(up.url)
            if headers.get("X-OxiCloud-Upload-State") != "completed":
                sys.exit(f"last chunk accepted but the upload is not completed (HEAD {status})")
            done_headers = headers
        else:
            chunk_seconds.append(took)
    except (TusCommunicationError, TusUploadFailed, requests.exceptions.RequestException) as e:
        failures += 1
        if failures > 300:
            sys.exit(f"giving up after {failures} consecutive failures: {e}")
        up = None
        time.sleep(1)

chunk_seconds.sort()
print(
    json.dumps(
        {
            "file_id": done_headers.get("X-OxiCloud-File-Id"),
            "save_kind": done_headers.get("X-OxiCloud-Save-Kind"),
            "content_hash": done_headers.get("X-OxiCloud-Content-Hash"),
            "seconds_this_process": round(time.monotonic() - started, 1),
            "resumed_at": resumed_at,
            "chunks_this_process": len(chunk_seconds),
            "median_chunk_seconds": round(chunk_seconds[len(chunk_seconds) // 2], 3)
            if chunk_seconds
            else None,
            "final_request_seconds": round(final_seconds, 1) if final_seconds is not None else None,
            "asked_again_after_timeout": retries_after_timeout,
        }
    )
)
