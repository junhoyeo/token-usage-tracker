// Adapted from Slopie's Wrapped share card (MIT). See assets/NOTICES.txt.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { createCanvas, GlobalFonts, loadImage, Path2D, type Image, type SKRSContext2D } from "@napi-rs/canvas";
import { getPublicOrigin } from "@/lib/seo/urls";
import { cardSizes, printedProfileUrl, type CardFormat, type CardTheme } from "./card";
import { compactTokens, getCharacter } from "./character";
import { capsuleStyle, drawInsignia } from "./insignia";
import { signature } from "./signature";
import { tierPalette } from "./tierPalette";
import { drawActivity } from "./activity";
import type { WrappedStats } from "./stats";

const fonts = {
  "Bricolage Grotesque": "bricolage-grotesque.woff2",
  "Departure Mono": "departure-mono.woff2",
  Geist: "geist.woff2",
  Doto: "doto.woff2",
};

// Only immutable artwork is shared across requests. No profile data or network fonts.
function asset(file: string) {
  return readFile(join(process.cwd(), "src/lib/wrapped/assets", file));
}

const images = new Map<string, Promise<Image>>();
const fontLoads = new Map<string, Promise<void>>();

// Coalesce concurrent reads, but let another request retry a transient
// read or decode failure on a warm server.
function loadOnce<T>(cache: Map<string, Promise<T>>, key: string, load: () => Promise<T>) {
  const pending = cache.get(key);
  if (pending) return pending;
  const result = load().catch(error => {
    cache.delete(key);
    throw error;
  });
  cache.set(key, result);
  return result;
}

function image(file: string) {
  return loadOnce(images, file, async () => loadImage(await asset(file)));
}

function loadFonts() {
  return Promise.all(Object.entries(fonts).map(([family, file]) =>
    loadOnce(fontLoads, family, async () => {
      if (!GlobalFonts.register(await asset(file), family)) throw new Error(`Cannot load ${family}`);
    }),
  ));
}

// Use the navigation wordmark at high resolution with theme-aware ink.
function wordmark(theme: CardTheme) {
  return loadOnce(images, `logo-${theme}`, async () => {
    const svg = await readFile(join(process.cwd(), "public/assets/hero-logo.svg"), "utf8");
    const scaled = svg.replace('width="131" height="25"', 'width="524" height="100"');
    return loadImage(Buffer.from(scaled.replaceAll("#FAFAFA", palettes[theme].ink)));
  });
}

const palettes = {
  dark: {
    ink: "#dfeaff", label: "#c2d2f5", line: "#aec9ff38",
    base: "#070b20",
  },
  light: {
    ink: "#30436f", label: "#3d4c73", line: "#40557933",
    glass: "#f9fcffc4", rim: "#ffffffde", base: "#dae6f7",
  },
};

export async function renderCard(stats: WrappedStats, format: CardFormat, theme: CardTheme, preview = false) {
  const character = getCharacter(stats);
  const dark = theme === "dark";
  const mythic = character.rarity?.name === "Mythic";
  const portrait = `plush-${character.id}.webp`;
  const [hero, emblem, grain, landscape, laurel, logo] = await Promise.all([
    image(dark ? "hero-2026-dark.webp" : "hero-2026-fur.webp"),
    image(dark ? `night-${portrait}` : portrait), image("grain-tile.png"),
    image(`snow-${dark ? "night" : "light"}.webp`), mythic ? image("laurel.webp") : null,
    wordmark(theme), loadFonts(),
  ]);
  const wide = format === "wide";
  const colors = palettes[theme];
  const { rarity } = character;
  const palette = tierPalette(rarity?.name);
  const accent = palette[theme][4];
  const { width, height } = cardSizes[format];
  // Only two fixed preview sizes. Downloads and Open Graph use the
  // untouched, full-resolution canvas and JPEG encoder.
  const renderScale = preview ? (wide ? 0.8 : 2 / 3) : 1;
  const canvas = createCanvas(width * renderScale, height * renderScale);
  const g = canvas.getContext("2d");
  g.scale(renderScale, renderScale);

  function font(family: keyof typeof fonts, size: number) {
    const weight = family === "Bricolage Grotesque" ? 440 : family === "Doto" ? 850 : 400;
    g.font = `${weight} ${size}px "${family}"`;
    g.fontVariationSettings = family === "Doto" ? '"ROND" 100, "wght" 850' : "normal";
    const tracking = family === "Departure Mono" ? 0.08 : family === "Bricolage Grotesque" ? -0.02 : 0;
    g.letterSpacing = `${size * tracking}px`;
  }

  // Use the actual glyph run as the gradient bounds, so short ranks and
  // long handles pick up both edges of the portrait's reflected light.
  function frostInk(left: number, centerY: number, span: number, size: number) {
    const finish = g.createLinearGradient(left, centerY - size * 0.45, left + span, centerY + size * 0.45);
    finish.addColorStop(0, dark ? "#9edcff" : "#2f598a");
    finish.addColorStop(0.31, dark ? "#e0f3ff" : "#314777");
    finish.addColorStop(0.54, dark ? "#d6dfff" : "#373e70");
    finish.addColorStop(0.81, dark ? "#d4c8ff" : "#57497f");
    finish.addColorStop(1, dark ? "#ffd9ef" : "#764e78");
    return finish;
  }

  function text(value: string, x: number, y: number, maxWidth: number,
    color: SKRSContext2D["fillStyle"] = colors.ink,
    align: "left" | "center" | "right" = "center") {
    g.fillStyle = color;
    g.textAlign = align;
    g.fillText(value, x, y, maxWidth);
  }

  function box(x: number, y: number, w: number, h: number, radius: number, fill: SKRSContext2D["fillStyle"]) {
    g.beginPath();
    g.roundRect(x, y, w, h, radius);
    g.fillStyle = fill;
    g.fill();
    g.lineWidth = 2;
    if (dark) {
      const edge = g.createLinearGradient(x, y, x + w, y + h);
      edge.addColorStop(0, "#a2dcff8a");
      edge.addColorStop(0.32, "#9dbfff33");
      edge.addColorStop(0.72, "#a2b0fe29");
      edge.addColorStop(1, "#edbff876");
      g.strokeStyle = edge;
    } else {
      g.strokeStyle = palettes.light.rim;
    }
    g.stroke();
  }

  function glow(x: number, y: number, radius: number, color: string) {
    const wash = g.createRadialGradient(x, y, 0, x, y, radius);
    wash.addColorStop(0, color);
    wash.addColorStop(1, `${color.slice(0, 7)}00`);
    g.fillStyle = wash;
    g.fillRect(x - radius, y - radius, 2 * radius, 2 * radius);
  }

  // Preserve the handle's case and proportions, even for a 39-character GitHub name.
  function heading(value: string, x: number, y: number, maxWidth: number, size: number,
    align: "left" | "center" = "center", color?: string) {
    font("Bricolage Grotesque", size);
    const fitted = Math.min(size, Math.floor(size * maxWidth / g.measureText(value).width));
    font("Bricolage Grotesque", fitted);
    const span = Math.min(g.measureText(value).width, maxWidth);
    const left = align === "center" ? x - span / 2 : x;
    g.save();
    if (dark && !color) {
      g.shadowColor = "#93bcff54";
      g.shadowBlur = fitted * 0.19;
    }
    text(value, x, y + fitted * 0.34, maxWidth, color ?? frostInk(left, y, span, fitted), align);
    g.restore();
  }

  // Crop around the softly lit hill in both aspect ratios. Fade the
  // portrait crop into the paper below the horizon for vertical exports.
  const sceneWidth = wide ? width : 2160;
  const sceneHeight = wide ? height : 1260;
  g.fillStyle = colors.base;
  g.fillRect(0, 0, width, height);
  g.drawImage(landscape, 0, 0, sceneWidth, sceneHeight);
  if (!wide) {
    const fade = g.createLinearGradient(0, 802, 0, sceneHeight);
    fade.addColorStop(0, colors.base + "00");
    fade.addColorStop(1, colors.base);
    g.fillStyle = fade;
    g.fillRect(0, 802, width, sceneHeight - 802);
  }

  const margin = wide ? 78 : 76;
  const cx = wide ? 355 : width / 2;
  const cy = wide ? 489 : 712;
  const size = wide ? 422 : 450;
  const handle = `@${stats.username}`;
  const footer = wide ? 857 : 1867;
  const logoWidth = wide ? 162 : 210;
  const logoHeight = logoWidth * logo.height / logo.width;
  const brandX = wide ? margin : width - margin - logoWidth;
  g.drawImage(logo, brandX, wide ? 42 : 69, logoWidth, logoHeight);
  font("Departure Mono", wide ? 22 : 25);
  text("WRAPPED", width - margin, wide ? 72 : 148, 194, colors.label, "right");
  if (laurel) {
    g.strokeStyle = dark ? "#f8e4ea90" : "#ffffffcf";
    g.lineWidth = 3;
    g.beginPath();
    g.roundRect(17, 17, width - 34, height - 34, 32);
    g.stroke();
  }
  // Align the signature's lowercase letters with the byline, leaving
  // enough space for the capital S and the tail of the p.
  const signatureWidth = wide ? 113 : 147;
  const signatureX = width - margin - signatureWidth;
  const scaleInk = signatureWidth / signature.width;
  g.save();
  g.translate(signatureX, footer - 71 * scaleInk);
  g.scale(scaleInk, scaleInk);
  g.translate(0, 11);
  g.rotate(-Math.PI / 60);
  g.lineJoin = g.lineCap = "round";
  g.strokeStyle = g.fillStyle = colors.ink;
  g.lineWidth = signature.strokeWidth;
  g.stroke(new Path2D(signature.strokes));
  const flourishes = new Path2D(signature.flourishes);
  g.lineWidth = 1.6;
  g.fill(flourishes);
  g.stroke(flourishes);
  g.restore();
  const byline = "Designed by";
  font("Geist", wide ? 19 : 24);
  const bylineWidth = g.measureText(byline).width + 2;
  const bylineEnd = signatureX - (wide ? 9 : 12);
  text(byline, bylineEnd, footer, bylineWidth, colors.label, "right");
  const urlWidth = bylineEnd - bylineWidth - margin - 65;
  font("Departure Mono", wide ? 21 : 26);
  g.letterSpacing = "0px";
  const printed = printedProfileUrl(new URL(getPublicOrigin()).host, stats.username,
    value => g.measureText(value).width <= urlWidth);
  text(printed, margin, footer, urlWidth, colors.ink, "left");

  const yearWidth = wide ? 454 : 286;
  const yearHeight = yearWidth * hero.height / hero.width;
  const yearX = wide ? cx - yearWidth / 2 : margin - 14;
  const yearY = wide ? 50 : 25;
  g.save();
  if (!dark) {
    // Carry the cool skylight and warm reflected snow across the title.
    const centerY = yearY + yearHeight / 2;
    glow(yearX + yearWidth * 0.29, centerY, yearWidth * 0.64, "#92b7ee75");
    glow(yearX + yearWidth * 0.76, centerY, yearWidth * 0.57, "#f9bbd460");
  }
  g.shadowColor = dark ? "#b3c3ff42" : "#5267b881";
  g.shadowBlur = dark ? 22 : yearWidth * 0.046;
  g.shadowOffsetY = dark ? 7 : yearWidth * 0.019;
  g.drawImage(hero, yearX, yearY, yearWidth, yearHeight);
  g.restore();

  // Diffuse light through the fur and a shallow contact shadow on the snow.
  const scale = size / Math.max(emblem.width, emblem.height);
  const ew = emblem.width * scale;
  const eh = emblem.height * scale;
  if (dark) {
    glow(cx - size * 0.26, cy - size * 0.16, size * 0.65, "#559dff38");
    glow(cx + size * 0.32, cy + size * 0.18, size * 0.55, "#cf7feb27");
  } else {
    glow(cx, cy, size * 0.79, "#92aadba0");
  }
  if (rarity) {
    glow(cx, cy + size * 0.12, size * 0.71, palette.tint + (dark ? "47" : "4a"));
  }
  g.save();
  g.translate(cx, cy + size * 0.47);
  g.scale(1, 0.12);
  glow(0, 0, ew * 0.49, dark ? "#1015357a" : "#495f9e72");
  g.restore();
  if (laurel) {
    // The open wreath sits behind the coat and shares the snowline.
    const wreathWidth = size * 1.36;
    const wreathHeight = size * 1.03;
    g.save();
    g.globalAlpha = dark ? 0.76 : 0.86;
    g.drawImage(laurel, cx - wreathWidth / 2, cy - wreathHeight / 2, wreathWidth, wreathHeight);
    g.restore();
  }
  g.drawImage(emblem, cx - ew / 2, cy - eh / 2, ew, eh);

  const titleX = wide ? 696 : cx;
  heading(handle, titleX, wide ? 141 : 321, wide ? 828 : 940, wide ? 108 : 130,
    wide ? "left" : "center");
  heading(character.name, cx, wide ? 759 : 992, wide ? 570 : 860, wide ? 56 : 68,
    "center", rarity ? accent : undefined);

  const x = wide ? titleX : 60;
  const w = width - x - (wide ? margin : 60);
  const rankY = wide ? 272 : 1128;
  const rankHeight = wide ? 108 : 132;
  const rank = stats.rank === null ? "Unranked" : `#${stats.rank.toLocaleString("en-US")}`;
  if (!rarity || !stats.rankedUsers || stats.rank === null) {
    heading(rank, x + w / 2, rankY, w, stats.rank === null ? 42 : 64);
  } else {
    const { tint, first } = capsuleStyle(rarity.name, stats.rank);
    const frost = g.createLinearGradient(x, rankY, x + w, rankY);
    frost.addColorStop(0, dark ? "#78bfff33" : "#ffffffce");
    frost.addColorStop(0.5, dark ? "#889aff13" : "#ffffff85");
    frost.addColorStop(1, tint + (dark ? "52" : "73"));
    box(x, rankY - rankHeight / 2, w, rankHeight, rankHeight / 2, frost);
    const rankSize = wide ? 58 : 64;
    const side = wide ? 43 : 48;
    const tierSize = rankSize;
    const markSize = wide ? 55 : 62;
    const tier = rarity.name;
    const tierColor = accent;
    // Keep the warm metallic light on the badge side of the capsule.
    const coolRank = first || mythic || rarity.name === "Legendary";
    const rankColor = coolRank ? tierPalette("Rare")[theme][4] : tierColor;
    const top = rarity.topPercent ? `TOP ${rarity.topPercent}%` : "";
    const end = x + w - side;
    font("Bricolage Grotesque", tierSize);
    const tierWidth = g.measureText(tier).width + 4;
    const tierY = top ? rankY - (wide ? 14 : 17) : rankY;
    const markX = end - tierWidth - markSize * 0.79;
    const count = `of ${stats.rankedUsers.toLocaleString("en-US")}`;
    const start = x + side;
    const space = markX - markSize / 2 - 30 - start;
    const countSize = wide ? 29 : 32;
    font("Geist", countSize);
    const countWidth = g.measureText(count).width + 2;
    font("Bricolage Grotesque", rankSize);
    const rankWidth = g.measureText(rank).width + 3;
    // Stack the population for long ranks instead of squeezing the two
    // numbers into the space reserved for the insignia and tier.
    const stack = rankWidth + countWidth + 13 > space;
    g.save();
    if (dark) {
      g.shadowColor = coolRank ? "#78bfff7a" : tint + "7a";
      g.shadowBlur = 17;
    }
    heading(rank, start, rankY - (stack ? countSize * 0.56 : 0), space, rankSize, "left", rankColor);
    if (dark) g.shadowColor = tint + "7a";
    font("Bricolage Grotesque", tierSize);
    text(tier, end, tierY + tierSize * 0.34, tierWidth, tierColor, "right");
    g.restore();
    drawInsignia(g, markX, tierY, markSize, rarity.name, stats.rank, dark, tierColor);
    if (top) {
      font("Departure Mono", wide ? 18 : 22);
      text(top, end, rankY + (wide ? 34 : 41), tierWidth, colors.label, "right");
    }
    font("Geist", countSize);
    if (stack) {
      font("Geist", countSize * 0.84);
      text(count, start, rankY + rankHeight * 0.35, space, colors.label, "left");
    } else {
      text(count, start + rankWidth + 13, rankY + countSize * 0.52, countWidth, colors.label, "left");
    }
  }

  const price = stats.cost.toLocaleString("en-US", {
    style: "currency", currency: "USD",
    ...(stats.cost >= 1_000_000
      ? { notation: "compact", maximumSignificantDigits: 3 }
      : { maximumFractionDigits: stats.cost < 100 ? 2 : 0 }),
  });

  // Give the currency value room for grouping separators and a symbol.
  const totals = [
    [compactTokens(stats.tokens), "TOKENS", 0.31],
    [price, "EST. COST", 0.38],
    [String(stats.activeDays), "ACTIVE DAYS", 0.31],
  ] as const;
  const valueY = wide ? 383 : 1264;
  const labelY = wide ? 442 : 1337;
  const valueSize = wide ? 64 : 74;
  let columnX = x;
  totals.forEach(([value, label, fraction], i) => {
    const column = w * fraction;
    if (i > 0) {
      g.fillStyle = colors.line;
      g.fillRect(columnX - 1, valueY - valueSize * 0.42, 2, labelY - valueY + valueSize * 0.42);
    }
    heading(value, columnX + column / 2, valueY, column - 24, valueSize);
    font("Departure Mono", wide ? 22 : 28);
    text(label, columnX + column / 2, labelY, column - 14, colors.label);
    columnX += column;
  });

  // Give the calendar a little more width without shifting the stat columns.
  const outset = wide ? 13 : 15;
  const panelX = x - outset;
  const panelWidth = w + 2 * outset;
  const pad = wide ? 27 : 32;
  const y = wide ? 494 : 1410;
  const h = wide ? 312 : 388;

  if (dark) {
    const glass = g.createLinearGradient(panelX, y, panelX + panelWidth, y + h);
    glass.addColorStop(0, "#1c3061bb");
    glass.addColorStop(0.53, "#101a39d9");
    glass.addColorStop(1, "#282044b0");
    box(panelX, y, panelWidth, h, wide ? 38 : 46, glass);
  } else {
    box(panelX, y, panelWidth, h, wide ? 38 : 46, palettes.light.glass);
  }
  const tools = stats.visibleTools.length;
  const details = [
    [String(stats.longestStreak), stats.longestStreak === 1 ? "DAY STREAK" : "DAYS STRAIGHT"],
    [compactTokens(stats.biggestDay), "PEAK DAY"],
    [String(tools), tools === 0 ? "TOOLS SHOWN" : tools === 1 ? "CODING TOOL" : "CODING TOOLS"],
  ];
  const divider = wide ? 599 : 1556;
  const detailSize = wide ? 48 : 57;
  details.forEach(([value, label], i) => {
    const column = w / details.length;
    const center = x + (i + 0.5) * column;
    font("Doto", detailSize);
    text(value, center, y + (wide ? 50 : 66), column - 24, colors.ink);
    font("Departure Mono", wide ? 19 : 25);
    text(label, center, y + (wide ? 83 : 111), column - 12, colors.label);
  });

  const gridX = panelX + pad;
  const gridWidth = panelWidth - 2 * pad;
  g.fillStyle = colors.line;
  g.fillRect(gridX, divider, gridWidth, 2);
  // Reserve a full row for each weekday between the rule and quarter labels.
  const gridTop = divider + (wide ? 21 : 26);
  const axisY = y + h - (wide ? 20 : 25);
  const gridHeight = axisY - gridTop - (wide ? 32 : 38);
  font("Departure Mono", wide ? 20 : 25);
  drawActivity(g, stats.counts, {
    x: gridX, y: gridTop, width: gridWidth, height: gridHeight, axisY,
    dark, tier: rarity?.name, label: colors.label,
  });

  const pattern = g.createPattern(grain, "repeat");
  if (pattern) {
    g.fillStyle = pattern;
    g.globalCompositeOperation = dark ? "screen" : "multiply";
    g.globalAlpha = dark ? 0.06 : 0.04;
    g.fillRect(0, 0, width, height);
  }
  return preview ? canvas.encode("webp", 81) : canvas.encode("jpeg", 90);
}
