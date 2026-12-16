// tus-js-client against OxiCloud's tus doors.
//   node js_client.mjs <endpoint> <authorization> <folder_id> <source file> [host]
// <endpoint> is /api/uploads/tus, or a WebDAV folder
// (/remote.php/dav/files/{user}/{folder}/), which names the folder itself:
// pass an empty <folder_id> then. <authorization> is the whole header
// value. [host] is sent as the Host header: which tenant is meant.
// 1. a chunked upload start to finish;
// 2. an upload aborted after two chunks and resumed from its URL by a
//    NEW Upload object (what a client does after a restart).
// Prints one line per upload: `<name> <file id>`; exits non-zero on error.
import fs from 'node:fs';
import * as tus from 'tus-js-client';

const [endpoint, authorization, folderId, source, host] = process.argv.slice(2);
const headers = { Authorization: authorization, ...(host && { Host: host }) };
const place = folderId ? { folder_id: folderId } : {};
const data = fs.readFileSync(source);
const chunkSize = 256 * 1024;

function fileIdOf(upload, lastResponse) {
  return lastResponse?.getHeader('X-OxiCloud-File-Id') ?? null;
}

function run(name, { uploadUrl = null, abortAfterChunks = 0 } = {}) {
  return new Promise((resolve, reject) => {
    let chunks = 0;
    let last = null;
    const upload = new tus.Upload(data, {
      endpoint,
      uploadUrl,
      headers,
      chunkSize,
      retryDelays: [0, 500],
      storeFingerprintForResuming: false,
      metadata: { filename: name, filetype: 'application/octet-stream', ...place },
      onError: reject,
      onAfterResponse: (_req, res) => {
        if (res.getHeader('X-OxiCloud-File-Id')) last = res;
      },
      onChunkComplete: () => {
        chunks += 1;
        if (abortAfterChunks && chunks === abortAfterChunks) {
          upload.abort().then(() => resolve({ aborted: true, url: upload.url }), reject);
        }
      },
      onSuccess: () => resolve({ aborted: false, url: upload.url, fileId: fileIdOf(upload, last) }),
    });
    upload.start();
  });
}

const whole = await run('js-whole.bin');
if (!whole.fileId) throw new Error('js-whole.bin: completed without X-OxiCloud-File-Id');
console.log(`js-whole.bin ${whole.fileId}`);

const cut = await run('js-resumed.bin', { abortAfterChunks: 2 });
if (!cut.aborted || !cut.url) throw new Error('js-resumed.bin: was meant to be aborted mid-way');
const resumed = await run('js-resumed.bin', { uploadUrl: cut.url });
if (!resumed.fileId) throw new Error('js-resumed.bin: resumed without X-OxiCloud-File-Id');
console.log(`js-resumed.bin ${resumed.fileId}`);
