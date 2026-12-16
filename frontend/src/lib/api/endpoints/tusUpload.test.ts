import { describe, it, expect, vi, beforeEach } from 'vitest';

// Keep the real `ApiError`: the refusal tests assert on its fields.
vi.mock('$lib/api/client', async () => {
	const actual = await vi.importActual<typeof import('$lib/api/client')>('$lib/api/client');
	return { ...actual, apiFetch: vi.fn() };
});
vi.mock('$lib/api/csrf', () => ({ getCsrfHeaders: () => ({}) }));

import { apiFetch } from '$lib/api/client';
import {
	TUS_CHUNK_BYTES,
	TUS_MAX_FAILURES,
	tusBackoffMs,
	tusBase64,
	tusFingerprint,
	tusMetadata,
	tusUpload,
	type TusDeps,
	type TusTarget
} from './tusUpload';

const f = vi.mocked(apiFetch);
const UPLOAD = '/api/uploads/tus/11111111-1111-4111-8111-111111111111';
const TARGET: TusTarget = { kind: 'create', folderId: 'folder-1', onConflict: 'fail' };

/** A file of `size` bytes that never allocates them. */
function fakeFile(size: number, name = 'film.mkv'): File {
	const file = {
		name,
		size,
		type: 'video/x-matroska',
		lastModified: 1_704_067_200_000,
		slice: (start: number, end: number) => ({ size: end - start }) as Blob
	};
	return file as unknown as File;
}

function memoryStorage(initial: Record<string, string> = {}) {
	const map = new Map(Object.entries(initial));
	return {
		map,
		getItem: (k: string) => map.get(k) ?? null,
		setItem: (k: string, v: string) => void map.set(k, v),
		removeItem: (k: string) => void map.delete(k)
	};
}

function deps(storage = memoryStorage()): TusDeps & { sleeps: number[] } {
	const sleeps: number[] = [];
	return {
		sleeps,
		storage,
		sleep: async (ms) => {
			sleeps.push(ms);
		}
	};
}

function answer(status: number, headers: Record<string, string> = {}, body?: unknown): Response {
	return new Response(body === undefined ? null : JSON.stringify(body), {
		status,
		headers: body === undefined ? headers : { 'Content-Type': 'application/json', ...headers }
	});
}

interface Call {
	method: string;
	url: string;
	offset: string | null;
	bytes: number;
}

function calls(): Call[] {
	return f.mock.calls.map(([url, init]) => {
		const headers = new Headers(init?.headers);
		const body = init?.body as { size?: number } | undefined;
		return {
			method: init?.method ?? 'GET',
			url: String(url),
			offset: headers.get('Upload-Offset'),
			bytes: body?.size ?? 0
		};
	});
}

/** A server that stores what it is sent. `fail(n)` decides what else happens. */
function server(
	size: number,
	script: (call: number, init: RequestInit) => Response | Error | null
) {
	let stored = 0;
	let n = 0;
	f.mockImplementation(async (_url, init = {}) => {
		n += 1;
		const scripted = script(n, init);
		if (scripted instanceof Error) throw scripted;
		if (scripted) return scripted;
		const headers = new Headers(init.headers);
		if (init.method === 'POST') return answer(201, { Location: UPLOAD, 'Upload-Offset': '0' });
		if (init.method === 'HEAD') {
			return answer(200, {
				'Upload-Offset': String(stored),
				'X-OxiCloud-Upload-State': stored === size ? 'completed' : 'active'
			});
		}
		if (init.method === 'PATCH') {
			const at = Number(headers.get('Upload-Offset'));
			if (at !== stored) {
				return answer(
					409,
					{ 'Upload-Offset': String(stored) },
					{ error: 'offset', error_type: 'OffsetMismatch' }
				);
			}
			stored += (init.body as { size: number }).size;
			return answer(204, {
				'Upload-Offset': String(stored),
				'X-OxiCloud-Upload-State': stored === size ? 'completed' : 'active'
			});
		}
		return answer(204);
	});
	return {
		get stored() {
			return stored;
		},
		/** As if a request arrived but its answer was lost. */
		accept(bytes: number) {
			stored += bytes;
		}
	};
}

beforeEach(() => {
	f.mockReset();
});

describe('tus helpers', () => {
	it('encodes metadata values as base64 of UTF-8', () => {
		expect(tusBase64('tus-a.txt')).toBe('dHVzLWEudHh0');
		// Not Latin-1: a name with an accent must survive `btoa`.
		expect(tusBase64('é')).toBe('w6k=');
	});

	it('writes the metadata the server reads', () => {
		const meta = tusMetadata(fakeFile(1, 'a b.mkv'), TARGET);
		const pairs = Object.fromEntries(meta.split(',').map((p) => p.split(' ') as [string, string]));
		expect(atob(pairs.filename)).toBe('a b.mkv');
		expect(atob(pairs.folder_id)).toBe('folder-1');
		expect(atob(pairs.on_conflict)).toBe('fail');
		// Milliseconds: the server reads `source_modified_at` as epoch ms.
		expect(atob(pairs.source_modified_at)).toBe('1704067200000');
		const replace = tusMetadata(fakeFile(1), {
			kind: 'replace',
			fileId: 'f1',
			expectedHash: 'abc'
		});
		expect(replace).toContain(`file_id ${btoa('f1')}`);
		expect(replace).toContain(`base_hash ${btoa('abc')}`);
		expect(replace).not.toContain('folder_id');
	});

	it('fingerprints the file and where it goes', () => {
		const a = tusFingerprint(fakeFile(10), TARGET);
		expect(a).toBe(tusFingerprint(fakeFile(10), TARGET));
		expect(a).not.toBe(tusFingerprint(fakeFile(11), TARGET));
		expect(a).not.toBe(tusFingerprint(fakeFile(10), { ...TARGET, folderId: 'folder-2' }));
	});

	it('backs off 1 s, 2 s, 4 s … and never more than 30 s', () => {
		expect([1, 2, 3, 4, 9].map(tusBackoffMs)).toEqual([1000, 2000, 4000, 8000, 30_000]);
	});
});

describe('tusUpload', () => {
	it('sends the file in order, one piece per request, and reports progress', async () => {
		const size = TUS_CHUNK_BYTES * 2 + 5;
		const srv = server(size, () => null);
		const progress: number[] = [];
		const d = deps();
		await tusUpload(fakeFile(size), TARGET, (p) => progress.push(p), undefined, d);

		expect(srv.stored).toBe(size);
		expect(calls().map((c) => [c.method, c.offset, c.bytes])).toEqual([
			['POST', null, 0],
			['PATCH', '0', TUS_CHUNK_BYTES],
			['PATCH', String(TUS_CHUNK_BYTES), TUS_CHUNK_BYTES],
			['PATCH', String(TUS_CHUNK_BYTES * 2), 5]
		]);
		expect(progress.at(-1)).toBe(1);
		expect(progress).toEqual([...progress].sort((a, b) => a - b));
		// Finished: nothing left to resume.
		expect(d.storage && [...(d.storage as ReturnType<typeof memoryStorage>).map]).toEqual([]);
	});

	// The reason this module exists. Before it, a dropped connection sent
	// a multi-gigabyte file again from byte 0 (multipart), or abandoned
	// it (delta has no per-chunk retry).
	it('after a dropped connection asks the server for the offset and continues from it', async () => {
		const size = TUS_CHUNK_BYTES * 3;
		// Call 3 is the second PATCH: the connection drops.
		const srv = server(size, (n) => (n === 3 ? new TypeError('Failed to fetch') : null));
		const d = deps();
		await tusUpload(fakeFile(size), TARGET, () => {}, undefined, d);

		expect(srv.stored).toBe(size);
		expect(d.sleeps).toEqual([1000]);
		const seen = calls();
		expect(seen.map((c) => c.method)).toEqual(['POST', 'PATCH', 'PATCH', 'HEAD', 'PATCH', 'PATCH']);
		// Never from 0 again, and no byte twice.
		expect(seen.filter((c) => c.method === 'PATCH').map((c) => c.offset)).toEqual([
			'0',
			String(TUS_CHUNK_BYTES),
			String(TUS_CHUNK_BYTES),
			String(TUS_CHUNK_BYTES * 2)
		]);
	});

	it('does not resend a piece that arrived although its answer was lost', async () => {
		const size = TUS_CHUNK_BYTES * 2;
		const srv = server(size, (n) => {
			if (n !== 2) return null;
			srv.accept(TUS_CHUNK_BYTES); // stored, but the client never hears
			return new TypeError('Failed to fetch');
		});
		await tusUpload(fakeFile(size), TARGET, () => {}, undefined, deps());
		expect(srv.stored).toBe(size);
		expect(
			calls()
				.filter((c) => c.method === 'PATCH')
				.map((c) => c.offset)
		).toEqual(['0', String(TUS_CHUNK_BYTES)]);
	});

	it('follows the offset a 409 reports instead of failing', async () => {
		const size = TUS_CHUNK_BYTES * 2;
		const srv = server(size, () => null);
		srv.accept(0);
		const storage = memoryStorage();
		// The first PATCH is answered as if the server were already further.
		let first = true;
		const real = f.getMockImplementation()!;
		f.mockImplementation(async (url, init = {}) => {
			if (init.method === 'PATCH' && first) {
				first = false;
				srv.accept(TUS_CHUNK_BYTES);
			}
			return real(url, init);
		});
		await tusUpload(fakeFile(size), TARGET, () => {}, undefined, deps(storage));
		expect(srv.stored).toBe(size);
		expect(calls().map((c) => c.method)).toEqual(['POST', 'PATCH', 'HEAD', 'PATCH']);
	});

	it('after a page reload finds the upload by fingerprint and continues, without creating one', async () => {
		const size = TUS_CHUNK_BYTES * 2;
		const file = fakeFile(size);
		const srv = server(size, () => null);
		srv.accept(TUS_CHUNK_BYTES); // what the earlier page had sent
		const storage = memoryStorage({ [tusFingerprint(file, TARGET)]: UPLOAD });
		const progress: number[] = [];
		await tusUpload(file, TARGET, (p) => progress.push(p), undefined, deps(storage));

		expect(calls().map((c) => [c.method, c.offset])).toEqual([
			['HEAD', null],
			['PATCH', String(TUS_CHUNK_BYTES)]
		]);
		expect(progress[0]).toBe(0.5);
		expect(storage.map.size).toBe(0);
	});

	it('starts over when the remembered upload has expired', async () => {
		const size = 10;
		const file = fakeFile(size);
		const storage = memoryStorage({ [tusFingerprint(file, TARGET)]: '/api/uploads/tus/old' });
		const srv = server(size, (n) => (n === 1 ? answer(410) : null));
		await tusUpload(file, TARGET, () => {}, undefined, deps(storage));
		expect(srv.stored).toBe(size);
		expect(calls().map((c) => c.method)).toEqual(['HEAD', 'POST', 'PATCH']);
	});

	it('ignores a remembered value that is not an upload URL', async () => {
		const file = fakeFile(10);
		const storage = memoryStorage({
			[tusFingerprint(file, TARGET)]: 'https://elsewhere.example/x'
		});
		server(10, () => null);
		await tusUpload(file, TARGET, () => {}, undefined, deps(storage));
		expect(calls()[0].method).toBe('POST');
		expect(calls().every((c) => c.url.startsWith('/api/uploads/tus'))).toBe(true);
	});

	it('finishes an upload whose last answer was lost with an empty request', async () => {
		const size = 10;
		const file = fakeFile(size);
		const storage = memoryStorage({ [tusFingerprint(file, TARGET)]: UPLOAD });
		let n = 0;
		f.mockImplementation(async (_url, init = {}) => {
			n += 1;
			if (init.method === 'HEAD') {
				// Every byte is there, but no file yet.
				return answer(200, { 'Upload-Offset': '10', 'X-OxiCloud-Upload-State': 'active' });
			}
			return answer(204, { 'Upload-Offset': '10', 'X-OxiCloud-Upload-State': 'completed' });
		});
		await tusUpload(file, TARGET, () => {}, undefined, deps(storage));
		expect(n).toBe(2);
		expect(calls()[1]).toMatchObject({ method: 'PATCH', offset: '10', bytes: 0 });
	});

	it('waits while another request is completing the upload', async () => {
		const size = 10;
		let n = 0;
		server(size, (call, init) => {
			if (init.method !== 'PATCH') return null;
			n += 1;
			return n === 1 ? answer(423, { 'Retry-After': '5' }) : null;
		});
		const d = deps();
		await tusUpload(fakeFile(size), TARGET, () => {}, undefined, d);
		expect(d.sleeps).toEqual([2000]);
	});

	it('retries a 5xx, and gives up after the limit with the last error', async () => {
		f.mockImplementation(async (_url, init = {}) =>
			init.method === 'POST' ? answer(201, { Location: UPLOAD }) : answer(503)
		);
		const d = deps();
		await expect(tusUpload(fakeFile(10), TARGET, () => {}, undefined, d)).rejects.toBeTruthy();
		expect(d.sleeps.length).toBe(TUS_MAX_FAILURES);
		expect(Math.max(...d.sleeps)).toBe(30_000);
	});

	// 409 (name taken), 412 (file changed), 507 (quota) and 403 must reach
	// the page as the same ApiError the other upload paths throw: its
	// conflict dialog and its "stop the batch on a full disk" key off them.
	it.each([
		[409, 'Conflict', false],
		[412, 'PreconditionFailed', false],
		[403, 'Forbidden', false],
		[507, 'QuotaExceeded', true]
	])('does not retry a %i and throws it as an ApiError', async (status, errorType, isQuota) => {
		f.mockImplementation(async (_url, init = {}) =>
			init.method === 'POST'
				? answer(status, {}, { error: 'no', error_type: errorType })
				: answer(204)
		);
		const d = deps();
		await expect(tusUpload(fakeFile(10), TARGET, () => {}, undefined, d)).rejects.toMatchObject({
			name: 'ApiError',
			status,
			errorType,
			isQuota
		});
		expect(f).toHaveBeenCalledTimes(1);
		expect(d.sleeps).toEqual([]);
	});

	it('a refusal at completion forgets the upload and removes it', async () => {
		const storage = memoryStorage();
		f.mockImplementation(async (_url, init = {}) => {
			if (init.method === 'POST') return answer(201, { Location: UPLOAD });
			if (init.method === 'PATCH') {
				return answer(409, { 'Upload-Offset': '10' }, { error: 'taken', error_type: 'Conflict' });
			}
			return answer(204);
		});
		await expect(
			tusUpload(fakeFile(10), TARGET, () => {}, undefined, deps(storage))
		).rejects.toMatchObject({ status: 409 });
		expect(calls().map((c) => c.method)).toEqual(['POST', 'PATCH', 'DELETE']);
		expect(storage.map.size).toBe(0);
	});

	it('cancelling stops, removes the upload on the server and forgets it', async () => {
		const size = TUS_CHUNK_BYTES * 3;
		const controller = new AbortController();
		const storage = memoryStorage();
		server(size, (n) => {
			if (n === 2) controller.abort(new Error('cancelled by user'));
			return null;
		});
		await expect(
			tusUpload(fakeFile(size), TARGET, () => {}, controller.signal, deps(storage))
		).rejects.toThrow('cancelled by user');
		expect(calls().at(-1)).toMatchObject({ method: 'DELETE', url: UPLOAD });
		expect(calls().filter((c) => c.method === 'PATCH').length).toBe(1);
		expect(storage.map.size).toBe(0);
	});

	it('works without storage (no resume across reloads, everything else the same)', async () => {
		const srv = server(10, () => null);
		await tusUpload(fakeFile(10), TARGET, () => {}, undefined, { ...deps(), storage: null });
		expect(srv.stored).toBe(10);
	});
});
