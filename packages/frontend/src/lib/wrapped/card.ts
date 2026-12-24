export const cardSizes = {
  wide: { width: 1600, height: 900 },
  story: { width: 1080, height: 1920 },
};

export type CardFormat = keyof typeof cardSizes;
export type CardTheme = "dark" | "light";

export function wrappedPath(username: string) {
  return `/u/${encodeURIComponent(username)}/wrapped/2026`;
}
