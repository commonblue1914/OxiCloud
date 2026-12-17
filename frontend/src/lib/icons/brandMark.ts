/**
 * The OxiNimbus mark (the cloud with the N), as path data.
 *
 * Two forms, drawn from the same geometry: three circles (two side lobes and
 * a dome) over a flat bottom, with a straight-edged N inside.
 *
 * - The COLOUR mark, `BRAND_CLOUD_PATH` + `BRAND_N_PATH` in
 *   `BRAND_LOGO_VIEWBOX` (830 × 533). `BrandLogo.svelte` draws it inline for
 *   the sidebar, the sign-in pages and the About dialog. The static files
 *   (`static/logo/logo-plain.svg`, `logo-maskable.svg`, `logo-full*.svg`,
 *   `og-image.svg`) and the four Askama `magic_link` pages carry the same two
 *   paths; `BrandLogo.test.ts` fails if any of them drifts.
 *
 * - The MONOCHROME glyph, `BRAND_MARK_PATH` in `BRAND_MARK_VIEWBOX`, coloured
 *   by whatever draws it. It is the same cloud and N, scaled into the frame
 *   the loader was built around (296 units wide, centred on 255,227) so the
 *   orbit in `LoaderMark.svelte` and the boot splash in `src/app.html` still
 *   fit it. The N is wound the opposite way to the cloud, so the default
 *   nonzero fill rule cuts it out and no consumer needs `fill-rule`.
 *
 * Two consumers cannot import this and keep their own literal, because they
 * render before or without any bundle: the boot splash in `src/app.html` and
 * the Askama templates. `AppSplash.test.ts` and `BrandLogo.test.ts` compare
 * those copies against these constants.
 *
 * The cloud outline starts at the bottom of the left lobe and runs clockwise
 * (up the left, over the dome, down the right, back along the bottom), which
 * matters when animating along it.
 */
export const BRAND_MARK_PATH =
	'M164.06 322.04A56.35 56.35 0 1 1 169.14 209.58A86.3 86.3 0 0 1 340.86 209.58A56.35 56.35 0 1 1 345.94 322.04ZM200.08 294.22H226.11V234.67L281.75 294.22H309.56V189.38H283.53V252.86L225.4 189.38H200.08Z';

/** The viewBox the monochrome glyph is authored for. */
export const BRAND_MARK_VIEWBOX = '95 67 320 320';

/** Outline of the colour mark's cloud, in `BRAND_LOGO_VIEWBOX` units. */
export const BRAND_CLOUD_PATH =
	'M160 533A158 158 0 1 1 174.23 217.64A242 242 0 0 1 655.77 217.64A158 158 0 1 1 670 533Z';

/** The N inside the colour mark, drawn white on top of the cloud. */
export const BRAND_N_PATH = 'M261 455V161H332L495 339V161H568V455H490L334 288V455Z';

/** The colour mark's box: the cloud touches all four edges. */
export const BRAND_LOGO_VIEWBOX = '0 0 830 533';
