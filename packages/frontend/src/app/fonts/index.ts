import localFont from "next/font/local";

/**
 * Cal Sans (https://github.com/calcom/sans, SIL OFL 1.1, see OFL.txt) is the typeface of the whole
 * site. Headlines and text are one variable font: its optical size follows the font size by itself,
 * and headlines also set the GEOM axis (`--v2-display-settings` in globals.css).
 * scripts/fonts/build_cal_sans.py builds both files.
 */
export const calSans = localFont({
  src: "./cal-sans-latin.woff2",
  weight: "400 700",
  variable: "--font-cal-sans",
  display: "swap",
});

/** Latin Extended and Vietnamese letters, mostly in people's names. Fetched only by a page that has one. */
export const calSansExtended = localFont({
  src: "./cal-sans-latin-ext.woff2",
  weight: "400 700",
  variable: "--font-cal-sans-ext",
  display: "swap",
  preload: false,
  adjustFontFallback: false,
  declarations: [{ prop: "unicode-range", value: "U+0100-036F, U+1E00-1EFF" }],
});
