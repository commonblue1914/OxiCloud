<script lang="ts">
	import { BRAND_CLOUD_PATH, BRAND_LOGO_VIEWBOX, BRAND_N_PATH } from '$lib/icons/brandMark';

	/**
	 * The OxiNimbus mark in colour: the blue cloud with the white N.
	 *
	 * Exists so the sidebar, the sign-in pages and the About dialog draw ONE
	 * copy of the logo. Before it, each of those surfaces inlined its own
	 * glyph path on its own tile, and the copies had already drifted apart
	 * (different viewBoxes) by the time the logo changed.
	 *
	 * Inline SVG rather than an `<img>` of `static/logo/logo-plain.svg`, for
	 * the reason `LoaderMark.svelte` gives: the SPA fallback answers a missing
	 * asset with `index.html`, which an `<img alt="">` renders as nothing.
	 * The gradient ids come from `$props.id()`, so two marks on one page (the
	 * sidebar and an open About dialog) never resolve each other's gradients.
	 *
	 * The colours are the logo's own, not theme tokens: the mark stays the
	 * same blue whatever accent colour a theme picks.
	 */
	interface Props {
		/** Rendered width in px; the height follows the mark's 830:533 ratio. */
		width?: number;
		/**
		 * Accessible name. Omitted (the usual case) marks the logo
		 * decorative, because the product name is printed next to it.
		 */
		title?: string;
		class?: string;
	}
	let { width = 44, title, class: className = '' }: Props = $props();

	const uid = $props.id();
	const height = $derived(Math.round((width * 533) / 830));
</script>

<svg
	class={`brand-logo ${className}`}
	viewBox={BRAND_LOGO_VIEWBOX}
	{width}
	{height}
	role={title ? 'img' : undefined}
	aria-hidden={title ? undefined : 'true'}
	aria-label={title}
>
	{#if title}<title>{title}</title>{/if}
	<defs>
		<linearGradient id={`${uid}-base`} gradientUnits="userSpaceOnUse" x1="0" y1="0" x2="0" y2="533">
			<stop offset="0" stop-color="#70b6ee" />
			<stop offset=".42" stop-color="#5896cb" />
			<stop offset=".75" stop-color="#4178aa" />
			<stop offset="1" stop-color="#2c5a87" />
		</linearGradient>
		<radialGradient id={`${uid}-shine`} gradientUnits="userSpaceOnUse" cx="337" cy="92" r="330">
			<stop offset="0" stop-color="#d8edfd" stop-opacity=".95" />
			<stop offset=".45" stop-color="#d8edfd" stop-opacity=".34" />
			<stop offset="1" stop-color="#d8edfd" stop-opacity="0" />
		</radialGradient>
	</defs>
	<path d={BRAND_CLOUD_PATH} fill={`url(#${uid}-base)`} />
	<path d={BRAND_CLOUD_PATH} fill={`url(#${uid}-shine)`} />
	<path d={BRAND_N_PATH} fill="#fff" />
</svg>

<style>
	.brand-logo {
		display: block;
		flex: none;
	}
</style>
