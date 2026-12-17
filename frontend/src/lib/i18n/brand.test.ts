import { readdirSync, readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';

/**
 * The fork ships as OxiNimbus, but its translations come from upstream
 * OxiCloud, so every upstream merge can bring the old product name back
 * into strings people read: email subjects, "About …", "Back to …". The
 * only translation that should still say OxiCloud is the credit line.
 * Internal names (`OXICLOUD_*` settings, the `oxicloud` command) are not
 * the product name and stay as they are; the match is case-sensitive so
 * they never trip it.
 */
const LOCALES_DIR = 'static/locales';
const CREDIT_KEY = 'user_menu.based_on';

function flatten(value: unknown, prefix = '', out: Record<string, string> = {}) {
	if (typeof value === 'string') {
		out[prefix] = value;
	} else if (value && typeof value === 'object') {
		for (const [key, child] of Object.entries(value)) {
			flatten(child, prefix ? `${prefix}.${key}` : key, out);
		}
	}
	return out;
}

describe('product name in translations', () => {
	const files = readdirSync(LOCALES_DIR).filter((f) => f.endsWith('.json'));

	it('finds the locale files', () => {
		expect(files).toContain('en.json');
	});

	for (const file of files) {
		it(`${file} names the product OxiNimbus and credits OxiCloud`, () => {
			const strings = flatten(JSON.parse(readFileSync(`${LOCALES_DIR}/${file}`, 'utf8')));
			const stale = Object.entries(strings)
				.filter(([key, text]) => key !== CREDIT_KEY && text.includes('OxiCloud'))
				.map(([key]) => key);
			expect(stale).toEqual([]);
			expect(strings[CREDIT_KEY]).toContain('OxiCloud');
		});
	}
});
