import { readFileSync, readdirSync } from 'node:fs';
import { resolve } from 'node:path';
import { describe, it, expect } from 'vitest';
import { render } from '@testing-library/svelte';
import BrandLogo from './BrandLogo.svelte';
import { BRAND_CLOUD_PATH, BRAND_N_PATH } from '$lib/icons/brandMark';

describe('BrandLogo', () => {
	it('draws the cloud and the N from the shared path data', () => {
		const { container } = render(BrandLogo);
		const ds = [...container.querySelectorAll('path')].map((p) => p.getAttribute('d'));
		expect(ds).toEqual([BRAND_CLOUD_PATH, BRAND_CLOUD_PATH, BRAND_N_PATH]);
	});

	// Two marks can share a page (the sidebar and an open About dialog). With
	// fixed gradient ids, `url(#…)` resolves to whichever copy comes first in
	// the document — and to nothing in some browsers once that copy is hidden.
	it('gives each instance its own gradient ids', () => {
		const a = render(BrandLogo).container;
		const b = render(BrandLogo).container;
		const ids = (c: HTMLElement) => [...c.querySelectorAll('[id]')].map((e) => e.id);
		expect(ids(a)).toHaveLength(2);
		expect(ids(a).some((id) => ids(b).includes(id))).toBe(false);
		const fill = a.querySelector('path')?.getAttribute('fill');
		expect(fill).toBe(`url(#${ids(a)[0]})`);
	});
});

// The static logo files and the Askama pages cannot import the constants, so
// each keeps a literal copy. Pinned after the 2026-12-17 logo change, which
// had to find the old cloud in thirteen places by hand: a copy that is not
// checked here is one that silently keeps an old drawing.
describe('copies of the mark outside the bundle', () => {
	const files = [
		'static/logo/logo-plain.svg',
		'static/logo/logo-maskable.svg',
		'static/logo/logo-full.svg',
		'static/logo/logo-full-dark.svg',
		'static/logo/og-image.svg',
		...readdirSync(resolve('../templates/magic_link'))
			.filter((f) => f.endsWith('.html'))
			.map((f) => `../templates/magic_link/${f}`)
	];

	it('covers the four magic-link pages', () => {
		expect(files.filter((f) => f.includes('magic_link'))).toHaveLength(4);
	});

	it.each(files)('%s carries the current cloud and N', (file) => {
		const text = readFileSync(resolve(file), 'utf-8');
		expect(text).toContain(BRAND_CLOUD_PATH);
		expect(text).toContain(BRAND_N_PATH);
	});
});
