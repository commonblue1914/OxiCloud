/**
 * Resumable upload of a large file over tus 1.0.0 (`/api/uploads/tus`).
 *
 * Used for files of `TUS_UPLOAD_MIN_SIZE` and more, where the other paths
 * do not hold up: the multipart upload is one request that starts again
 * from byte 0 when the connection drops, and the delta upload has no
 * per-chunk retry and runs under a 4-minute deadline. A multi-gigabyte
 * video needs neither.
 *
 * How it resumes:
 * - **A dropped connection, a sleeping laptop, a server restart:** the
 *   loop waits, asks the server where the upload stands (`HEAD`) and
 *   carries on from that offset. The server only reports bytes it has
 *   stored durably, so nothing is sent twice and nothing is skipped.
 * - **A page reload:** the upload's URL is remembered in `localStorage`
 *   under a fingerprint of the file (name, size, modification time,
 *   destination). Choosing the same file again finds it and continues.
 *   The browser cannot keep the file handle itself across a reload.
 *
 * The server keeps an unfinished upload for 24 hours from its creation
 * (`Upload-Expires`). After that the remembered URL answers 410 and the
 * upload starts over.
 *
 * Server side: `docs/architecture/resumable-uploads.md`.
 */
import { apiFetch } from '$lib/api/client';
import { uploadErrorFromResponse } from './files';

/** Files this large or larger go through tus. */
export const TUS_UPLOAD_MIN_SIZE = 100 * 1024 * 1024;
/** Bytes per PATCH. 10 MB, the piece size OpenCloud's clients use. */
export const TUS_CHUNK_BYTES = 10_000_000;
/** Consecutive failed attempts (with no byte accepted in between) before giving up. */
export const TUS_MAX_FAILURES = 30;

const TUS_PATH = '/api/uploads/tus';
const TUS_VERSION = '1.0.0';
const STORAGE_PREFIX = 'oxi:tus:';

export type TusTarget =
	| { kind: 'create'; folderId: string; onConflict: 'fail' | 'rename' | 'replace' }
	| { kind: 'replace'; fileId: string; expectedHash?: string };

/** What the page needs replaced in tests: time and the place URLs are remembered. */
export interface TusDeps {
	sleep: (ms: number) => Promise<void>;
	storage: Pick<Storage, 'getItem' | 'setItem' | 'removeItem'> | null;
}

function defaultDeps(): TusDeps {
	let storage: TusDeps['storage'] = null;
	try {
		storage = globalThis.localStorage ?? null;
	} catch {
		// Storage can be blocked (private mode, policy): the upload still
		// works and still survives a dropped connection, just not a reload.
	}
	return { sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)), storage };
}

/** `Upload-Metadata` value: base64 of the UTF-8 bytes. */
export function tusBase64(value: string): string {
	const bytes = new TextEncoder().encode(value);
	let binary = '';
	for (const byte of bytes) binary += String.fromCharCode(byte);
	return btoa(binary);
}

/** The `Upload-Metadata` header for `file` going to `target`. */
export function tusMetadata(file: File, target: TusTarget): string {
	const pairs: [string, string][] = [['filename', file.name]];
	if (target.kind === 'create') {
		pairs.push(['folder_id', target.folderId], ['on_conflict', target.onConflict]);
	} else {
		pairs.push(['file_id', target.fileId]);
		if (target.expectedHash) pairs.push(['base_hash', target.expectedHash]);
	}
	if (file.type) pairs.push(['filetype', file.type]);
	if (file.lastModified) pairs.push(['source_modified_at', String(file.lastModified)]);
	return pairs.map(([key, value]) => `${key} ${tusBase64(value)}`).join(',');
}

/** Identifies "the same file to the same place" across a page reload. */
export function tusFingerprint(file: File, target: TusTarget): string {
	const where =
		target.kind === 'create'
			? `folder:${target.folderId}:${target.onConflict}`
			: `file:${target.fileId}:${target.expectedHash ?? ''}`;
	return `${STORAGE_PREFIX}${file.name}:${file.size}:${file.lastModified}:${where}`;
}

/** Wait before attempt `failures + 1`: 1 s, 2 s, 4 s … capped at 30 s. */
export function tusBackoffMs(failures: number): number {
	return Math.min(30_000, 1000 * 2 ** Math.max(0, failures - 1));
}

type Standing =
	| { kind: 'active'; offset: number }
	| { kind: 'completing' }
	| { kind: 'done' }
	| { kind: 'gone' };

function offsetOf(response: Response): number | null {
	const raw = response.headers.get('Upload-Offset');
	if (raw === null || !/^\d+$/.test(raw)) return null;
	return Number(raw);
}

function isCompleted(response: Response): boolean {
	return response.headers.get('X-OxiCloud-Upload-State') === 'completed';
}

/** A status worth another attempt rather than an error for the user. */
function isTransientStatus(status: number): boolean {
	// 507 is the quota speaking, not a server in trouble.
	return status === 408 || status === 429 || (status >= 500 && status !== 507);
}

function aborted(signal: AbortSignal | undefined): unknown {
	return signal?.reason ?? new Error('upload cancelled');
}

/** Where the upload at `url` stands. Throws on a transient failure. */
async function standing(url: string, signal?: AbortSignal): Promise<Standing> {
	const response = await apiFetch(url, {
		method: 'HEAD',
		headers: { 'Tus-Resumable': TUS_VERSION },
		cache: 'no-store',
		signal
	});
	if (response.status === 404 || response.status === 410) return { kind: 'gone' };
	if (!response.ok) throw await uploadErrorFromResponse(response, url);
	if (isCompleted(response)) return { kind: 'done' };
	if (response.headers.get('X-OxiCloud-Upload-State') === 'completing') {
		return { kind: 'completing' };
	}
	const offset = offsetOf(response);
	if (offset === null) throw new Error('tus: the server did not report an offset');
	return { kind: 'active', offset };
}

async function create(file: File, target: TusTarget, signal?: AbortSignal): Promise<string> {
	const response = await apiFetch(TUS_PATH, {
		method: 'POST',
		headers: {
			'Tus-Resumable': TUS_VERSION,
			'Upload-Length': String(file.size),
			'Upload-Metadata': tusMetadata(file, target)
		},
		signal
	});
	if (!response.ok) throw await uploadErrorFromResponse(response, TUS_PATH);
	const location = response.headers.get('Location');
	if (!location) throw new Error('tus: the server did not return an upload URL');
	// Same-origin path; `apiFetch` adds the app's base path itself.
	return new URL(location, 'http://tus.invalid').pathname;
}

/** Best effort: tell the server a cancelled upload can go. */
async function terminate(url: string): Promise<void> {
	try {
		await apiFetch(url, { method: 'DELETE', headers: { 'Tus-Resumable': TUS_VERSION } });
	} catch {
		// It expires on its own.
	}
}

/**
 * Upload `file` to `target`, resuming where an earlier attempt stopped.
 * Resolves when the server has stored the file. Rejects with the same
 * `ApiError` (`status`, `errorType`, `isQuota`) the other upload paths
 * throw, so the caller's conflict/quota handling applies unchanged.
 */
export async function tusUpload(
	file: File,
	target: TusTarget,
	onProgress: (fraction: number) => void,
	signal?: AbortSignal,
	deps: TusDeps = defaultDeps()
): Promise<void> {
	const key = tusFingerprint(file, target);
	const remember = (url: string) => {
		try {
			deps.storage?.setItem(key, url);
		} catch {
			// Full or blocked storage only costs the reload-resume.
		}
	};
	const forget = () => {
		try {
			deps.storage?.removeItem(key);
		} catch {
			// Nothing to do.
		}
	};
	const recall = (): string | null => {
		try {
			const url = deps.storage?.getItem(key) ?? null;
			return url && url.startsWith(`${TUS_PATH}/`) ? url : null;
		} catch {
			return null;
		}
	};

	let url = recall();
	let offset = 0;
	/** `true` once `offset` is known to be what the server holds. */
	let inSync = false;
	let failures = 0;

	for (;;) {
		if (signal?.aborted) {
			if (url) {
				await terminate(url);
				forget();
			}
			throw aborted(signal);
		}
		try {
			if (!url) {
				url = await create(file, target, signal);
				remember(url);
				offset = 0;
				inSync = true;
			} else if (!inSync) {
				const now = await standing(url, signal);
				if (now.kind === 'gone') {
					// Expired or removed: start over.
					forget();
					url = null;
					continue;
				}
				if (now.kind === 'done') {
					forget();
					onProgress(1);
					return;
				}
				if (now.kind === 'completing') {
					// Another request is storing the file: wait for it.
					await deps.sleep(2000);
					continue;
				}
				offset = now.offset;
				inSync = true;
				onProgress(file.size ? offset / file.size : 1);
			}

			const end = Math.min(offset + TUS_CHUNK_BYTES, file.size);
			const response = await apiFetch(url, {
				method: 'PATCH',
				headers: {
					'Tus-Resumable': TUS_VERSION,
					'Upload-Offset': String(offset),
					'Content-Type': 'application/offset+octet-stream'
				},
				// An empty body at the final offset asks the server to
				// finish an upload whose last answer was lost.
				body: file.slice(offset, end),
				signal
			});

			if (response.ok) {
				const before = offset;
				offset = offsetOf(response) ?? end;
				onProgress(file.size ? Math.min(1, offset / file.size) : 1);
				if (isCompleted(response)) {
					forget();
					return;
				}
				if (offset > before) {
					failures = 0;
					continue;
				}
				// Accepted, no byte gained and not finished: not an
				// answer this loop may spin on.
				throw new Error('tus: the upload did not advance');
			}
			if (response.status === 423) {
				inSync = false;
				await deps.sleep(2000);
				continue;
			}
			if (isTransientStatus(response.status)) {
				throw new Error(`tus: server answered ${response.status}`);
			}
			const error = await uploadErrorFromResponse(response, url);
			if (response.status === 409 && error.errorType === 'OffsetMismatch') {
				// The server holds a different offset than we thought (a
				// request whose answer was lost did arrive). Ask and go on.
				inSync = false;
				continue;
			}
			if (response.status === 404 || response.status === 410) {
				// Expired or removed under us: start over once more.
				forget();
				url = null;
				inSync = false;
				failures += 1;
				if (failures > TUS_MAX_FAILURES) throw error;
				continue;
			}
			// A refusal the user has to see: name conflict, changed file,
			// quota, permission. The bytes stay on the server until the
			// upload expires; forget the URL so a retry starts clean.
			forget();
			await terminate(url);
			throw error;
		} catch (error) {
			if (signal?.aborted) continue; // handled at the top of the loop
			if (isRefusal(error)) throw error;
			failures += 1;
			if (failures > TUS_MAX_FAILURES) throw error;
			inSync = false;
			await deps.sleep(tusBackoffMs(failures));
		}
	}
}

/** An answer from the server that retrying will not change. */
function isRefusal(error: unknown): boolean {
	const status = (error as { status?: unknown } | null)?.status;
	return typeof status === 'number' && !isTransientStatus(status);
}
