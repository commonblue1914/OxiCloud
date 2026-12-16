"""tuspy against OxiCloud's /api/uploads/tus.

    python py_client.py <endpoint> <token> <folder_id> <source file>

1. a chunked upload start to finish;
2. an upload stopped after two chunks and resumed from its URL by a new
   uploader object.
Prints one line per upload: `<name> <upload url>`; exits non-zero on error.
(tuspy does not expose response headers, so run.sh finds the files by
name.)
"""
import sys

from tusclient import client

endpoint, token, folder_id, source = sys.argv[1:5]
CHUNK = 256 * 1024
tus = client.TusClient(endpoint, headers={"Authorization": f"Bearer {token}"})


def uploader(name, url=None):
    return tus.uploader(
        source,
        chunk_size=CHUNK,
        url=url,
        metadata={"filename": name, "filetype": "application/octet-stream", "folder_id": folder_id},
    )


whole = uploader("py-whole.bin")
whole.upload()
print(f"py-whole.bin {whole.url}")

cut = uploader("py-resumed.bin")
cut.upload_chunk()
cut.upload_chunk()
assert 0 < cut.offset < cut.get_file_size(), "py-resumed.bin: was meant to stop mid-way"
resumed = uploader("py-resumed.bin", url=cut.url)
assert resumed.offset == cut.offset, f"resume offset {resumed.offset} != {cut.offset}"
resumed.upload()
print(f"py-resumed.bin {resumed.url}")
