export const cardSizes = {
  wide: { width: 1600, height: 900 },
  story: { width: 1080, height: 1920 },
};

export type CardFormat = keyof typeof cardSizes;
export type CardTheme = "dark" | "light";

export function wrappedPath(username: string) {
  return `/u/${encodeURIComponent(username)}/wrapped/2026`;
}

// Only the printed URL is abbreviated. Navigation and sharing use the full handle.
export function printedProfileUrl(host: string, username: string, fits: (value: string) => boolean) {
  const prefix = `${host}/u/`;
  const full = prefix + username;
  if (username.length <= 20 && fits(full)) return full;

  const base = fits(prefix + "…") ? prefix : "@";
  for (let end = Math.min(username.length - 1, 19); end > 0; end--) {
    const shortened = base + username.slice(0, end).replace(/-+$/, "") + "…";
    if (fits(shortened)) return shortened;
  }
  return base + "…";
}
