// Adapted from Slopie's Wrapped share card (MIT). See assets/NOTICES.txt.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { createCanvas, GlobalFonts, loadImage, type Image } from "@napi-rs/canvas";
import { getPublicOrigin } from "@/lib/seo/urls";
import { cardSizes, type CardFormat, type CardTheme } from "./card";
import { compactTokens, getCharacter, tokenTier } from "./character";
import { WRAPPED_RANGE, type WrappedStats } from "./stats";

const fonts = {
  "Bricolage Grotesque": "bricolage-grotesque.woff2",
  "Departure Mono": "departure-mono.woff2",
  Doto: "doto.woff2",
  Geist: "geist.woff2",
};

// Only immutable artwork is shared across requests. No profile data or network fonts.
function asset(file: string) {
  return readFile(join(process.cwd(), "src/lib/wrapped/assets", file));
}

let fontsReady: Promise<void[]> | undefined;
const images = new Map<string, Promise<Image>>();

function image(file: string) {
  let result = images.get(file);
  if (!result) {
    result = asset(file).then((bytes) => loadImage(bytes));
    images.set(file, result);
  }
  return result;
}

const palettes = {
  dark: {
    ink: "#eef0ff", label: "#bec4ef", line: "#eef0ff36", accent: "#b9a8ff", onAccent: "#070a1f",
    chip: "#aab4ff1a", rim: "#eef0ff38", on: "#cdbfff", off: "#eef0ff20",
  },
  light: {
    ink: "#1a1d2b", label: "#50566d", line: "#1a1d2b29", accent: "#4c5bf0", onAccent: "#fff",
    chip: "#ffffff99", rim: "#fffffff2", on: "#4c5bf0", off: "#1a1d2b1a",
  },
};

export async function renderCard(stats: WrappedStats, format: CardFormat, theme: CardTheme) {
  const character = getCharacter(stats);
  fontsReady ??= Promise.all(Object.entries(fonts).map(async ([family, file]) => {
    if (!GlobalFonts.register(await asset(file), family)) throw new Error(`Cannot load ${family}`);
  }));
  const [hero, emblem, grain] = await Promise.all([
    image(`hero-2026-${theme}.webp`), image(`emblem-${character.id}.webp`), image("grain-tile.png"), fontsReady,
  ]);
  const wide = format === "wide";
  const dark = theme === "dark";
  const colors = palettes[theme];
  const { width, height } = cardSizes[format];
  const canvas = createCanvas(width, height);
  const g = canvas.getContext("2d");

  function font(family: keyof typeof fonts, size: number) {
    const weight = family === "Bricolage Grotesque" ? 440 : family === "Doto" ? 600 : 400;
    g.font = `${weight} ${size}px "${family}"`;
    g.fontVariationSettings = family === "Doto" ? '"ROND" 100, "wght" 600' : "normal";
    const tracking = family === "Departure Mono" ? 0.08 : family === "Bricolage Grotesque" ? -0.02 : 0;
    g.letterSpacing = `${size * tracking}px`;
  }

  function text(value: string, x: number, y: number, maxWidth: number, color = colors.ink,
    align: "left" | "center" | "right" = "center") {
    g.fillStyle = color;
    g.textAlign = align;
    g.fillText(value, x, y, maxWidth);
  }

  function box(x: number, y: number, w: number, h: number, radius: number, fill = colors.chip) {
    g.beginPath();
    g.roundRect(x, y, w, h, radius);
    g.fillStyle = fill;
    g.fill();
    g.lineWidth = 2;
    g.strokeStyle = colors.rim;
    g.stroke();
  }

  function glow(x: number, y: number, radius: number, color: string) {
    const wash = g.createRadialGradient(x, y, 0, x, y, radius);
    wash.addColorStop(0, color);
    wash.addColorStop(1, `${color.slice(0, 7)}00`);
    g.fillStyle = wash;
    g.fillRect(x - radius, y - radius, 2 * radius, 2 * radius);
  }

  const paper = g.createLinearGradient(0, 0, 0, height);
  paper.addColorStop(0, dark ? "#0a0d29" : "#f4f5f9");
  paper.addColorStop(1, dark ? "#182369" : "#eef0fb");
  g.fillStyle = paper;
  g.fillRect(0, 0, width, height);
  glow(0, 0, width * 0.8, dark ? "#b9a8ff1c" : "#cdbdf660");
  glow(width, 0, width * 0.7, dark ? "#ff9ec70f" : "#bfd8ff80");
  glow(width * 0.2, height, width * 0.7, dark ? "#4c5bf038" : "#ffd2b060");

  const margin = wide ? 80 : 84;
  const header = wide ? 84 : 120;
  const footer = wide ? 864 : 1872;
  font("Departure Mono", wide ? 22 : 26);
  text(`${stats.username.toUpperCase()}’S 2026`, margin, header, width - 2 * margin - 180, colors.ink, "left");
  text("TOKSCALE", width - margin, header, 160, colors.label, "right");
  font("Departure Mono", wide ? 22 : 28);
  g.letterSpacing = "0px";
  text(`${new URL(getPublicOrigin()).host}/u/${stats.username}`, margin, footer, width - 2 * margin - 290, colors.ink, "left");
  font("Departure Mono", wide ? 16 : 21);
  text("DESIGN BY SLOPIE", width - margin, footer, 268, colors.label, "right");

  const cx = wide ? 380 : width / 2;
  const cy = wide ? 580 : 718;
  const yearWidth = wide ? 480 : 720;
  const size = wide ? 480 : 505;
  g.drawImage(hero, cx - yearWidth / 2, wide ? 104 : 120, yearWidth, yearWidth * hero.height / hero.width);
  glow(cx, cy, size * 0.8, dark ? "#6e75ff70" : "#b0b8ff80");
  g.drawImage(emblem, cx - size / 2, cy - size / 2, size, size);

  // Sparkles stay in the margins, clear of names and numbers of any length.
  for (const [x, y, r] of [[0.07, 0.22, 7], [0.92, 0.3, 9], [0.10, 0.45, 12], [0.9, 0.44, 5], [0.06, 0.56, 6], [0.94, 0.57, 10]]) {
    const px = x * (wide ? 720 : width);
    const py = y * (wide ? 1250 : height);
    g.fillStyle = dark ? "#cdbfffaa" : "#8c92e0aa";
    g.beginPath();
    for (let i = 0; i < 8; i++) {
      const radius = i % 2 === 0 ? r : r / 4;
      g.lineTo(px + radius * Math.cos(i * Math.PI / 4), py + radius * Math.sin(i * Math.PI / 4));
    }
    g.fill();
  }

  const titleX = wide ? 720 : cx;
  const align = wide ? "left" : "center";
  font("Bricolage Grotesque", wide ? 96 : 120);
  text(character.name.toLowerCase(), titleX, wide ? 197 : 1065, wide ? 810 : 908, colors.ink, align);
  font("Geist", wide ? 26 : 34);
  text(character.line, titleX, wide ? 247 : 1118, wide ? 810 : 900, colors.label, align);

  const tags = [tokenTier(stats.tokens), character.rarity];
  if (stats.rank !== null) tags.push(`#${stats.rank.toLocaleString("en-US")} in 2026`);
  const tagSize = wide ? 18 : 24;
  font("Departure Mono", tagSize);
  const pills = tags.map((tag) => tag.toUpperCase());
  const widths = pills.map((tag) => g.measureText(tag).width + tagSize * 1.8);
  const gap = tagSize * 0.6;
  const pillsWidth = widths.reduce((a, b) => a + b) + gap * (tags.length - 1);
  let left = wide ? titleX : (width - pillsWidth) / 2;
  const top = wide ? 274 : 1149;
  pills.forEach((tag, i) => {
    box(left, top, widths[i], tagSize * 2.1, tagSize, i === 0 ? colors.accent : colors.chip);
    text(tag, left + widths[i] / 2, top + tagSize * 1.4, widths[i], i === 0 ? colors.onAccent : colors.ink);
    left += widths[i] + gap;
  });

  function row(items: [string, string][], x: number, y: number, w: number, chips: boolean) {
    const gap = chips ? (wide ? 16 : 22) : 0;
    const column = (w - gap * 2) / 3;
    const h = chips ? (wide ? 106 : 142) : (wide ? 88 : 108);
    const big = chips ? (wide ? 46 : 64) : (wide ? 84 : 104);
    const small = chips ? (wide ? 15 : 20) : (wide ? 18 : 24);
    font("Doto", big);
    const widest = Math.max(...items.map(([value]) => g.measureText(value).width));
    const fitted = Math.min(big, Math.floor(big * (column - 30) / widest));
    items.forEach(([value, label], i) => {
      const left = x + i * (column + gap);
      if (chips) box(left, y, column, h, wide ? 22 : 28);
      else if (i > 0) {
        g.fillStyle = colors.line;
        g.fillRect(left - 1, y, 2, h);
      }
      font("Doto", fitted);
      text(value, left + column / 2, y + h * 0.34 + fitted * 0.35, column - 20);
      font("Departure Mono", small);
      text(label, left + column / 2, y + h * (chips ? 0.8 : 0.98), column - 20, colors.label);
    });
  }

  row([
    [String(stats.longestStreak), "DAY STREAK"],
    [compactTokens(stats.biggestDay), "BIGGEST DAY"],
    [String(stats.agentCount), "VISIBLE AGENTS"],
  ], wide ? 696 : 84, wide ? 360 : 1230, wide ? 824 : 912, true);

  const x = wide ? 696 : 60;
  const y = wide ? 516 : 1410;
  const w = wide ? 824 : 960;
  const h = wide ? 302 : 392;
  const pad = wide ? 38 : 55;
  glow(x + w * 0.15, y, w * 0.6, dark ? "#b9a8ff45" : "#cdbdf680");
  glow(x + w, y + h, w * 0.64, dark ? "#ff9ec730" : "#f6b8c488");
  box(x, y, w, h, wide ? 40 : 48, dark ? "#aab4ff32" : "#ffffff92");
  const price = stats.cost.toLocaleString("en-US", {
    style: "currency", currency: "USD", maximumFractionDigits: stats.cost < 100 ? 2 : 0,
  });
  row([
    [compactTokens(stats.tokens), "TOKENS"],
    [price, "EST. COST"],
    [String(stats.activeDays), "ACTIVE DAYS"],
  ], x + pad, y + pad, w - 2 * pad, false);

  const divider = wide ? 660 : 1600;
  g.fillStyle = colors.line;
  g.fillRect(x + pad, divider, w - 2 * pad, 2);
  font("Departure Mono", wide ? 15 : 21);
  text("YOUR YEAR IN DAYS  ·  DAILY TOKENS", x + pad, divider + (wide ? 29 : 44), w - 2 * pad, colors.label, "left");
  const offset = new Date(WRAPPED_RANGE.start).getUTCDay();
  const cell = (w - 2 * pad) / Math.ceil((stats.counts.length + offset) / 7);
  stats.counts.forEach((tokens, i) => {
    const col = Math.floor((i + offset) / 7);
    const day = (i + offset) % 7;
    const px = x + pad + (col + 0.5) * cell;
    const py = divider + (wide ? 42 : 64) + (day + 0.5) * cell;
    g.beginPath();
    if (tokens > 0) {
      g.fillStyle = colors.on;
      g.globalAlpha = 0.55 + 0.45 * Math.sqrt(tokens / stats.biggestDay);
      g.roundRect(px - cell * 0.375, py - cell * 0.375, cell * 0.75, cell * 0.75, cell * 0.24);
    } else {
      g.fillStyle = colors.off;
      g.arc(px, py, cell * 0.27, 0, Math.PI * 2);
    }
    g.fill();
    g.globalAlpha = 1;
  });

  const pattern = g.createPattern(grain, "repeat");
  if (pattern) {
    g.fillStyle = pattern;
    g.globalCompositeOperation = dark ? "screen" : "multiply";
    g.globalAlpha = dark ? 0.12 : 0.1;
    g.fillRect(0, 0, width, height);
  }
  return canvas.encode("jpeg", 88);
}
