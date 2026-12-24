// Adapted from Slopie's Wrapped share card (MIT). See assets/NOTICES.txt.
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { createCanvas, GlobalFonts, loadImage, type Image, type SKRSContext2D } from "@napi-rs/canvas";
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

// The glow and activity grid echo the badge, but the name carries the meaning.
const accents = {
  Mythic: { dark: "#ffe2a6", light: "#824109" },
  Legendary: { dark: "#ffcf83", light: "#96520d" },
  Epic: { dark: "#c5adff", light: "#643ec2" },
  Rare: { dark: "#84d9ff", light: "#095fae" },
  Uncommon: { dark: "#81e6c4", light: "#006e5e" },
  Common: { dark: "#c6d6fa", light: "#405986" },
};

const palettes = {
  dark: {
    ink: "#eef0ff", label: "#bec4ef", line: "#eef0ff36", onAccent: "#070a1f",
    chip: "#aab4ff1a", rim: "#eef0ff38", off: "#eef0ff20",
  },
  light: {
    ink: "#1a1d2b", label: "#50566d", line: "#1a1d2b29", onAccent: "#fff",
    chip: "#ffffff99", rim: "#fffffff2", off: "#1a1d2b1a",
  },
};

// Mirror one laurel branch around the Mythic mascot.
function drawLaurels(g: SKRSContext2D, x: number, y: number, size: number) {
  g.save();
  g.translate(x, y);
  g.scale(size / 480, size / 480);
  const gold = g.createLinearGradient(0, -210, 0, 220);
  gold.addColorStop(0, "#ffc05e");
  gold.addColorStop(0.34, "#fff4c7");
  gold.addColorStop(0.74, "#f5a847");
  gold.addColorStop(1, "#ffdc85");
  g.strokeStyle = g.fillStyle = gold;
  g.lineWidth = 4.8;
  g.lineCap = "round";
  const radius = 242;
  for (const side of [-1, 1]) {
    g.save();
    g.scale(side, 1);
    g.beginPath();
    g.arc(0, -26, radius, -0.59, 1.11);
    g.stroke();
    for (let i = 0; i < 12; i++) {
      const angle = -0.59 + i * 0.143;
      g.save();
      g.translate(radius * Math.cos(angle), -26 + radius * Math.sin(angle));
      g.rotate(angle);
      for (const leaf of [-1, 1]) {
        g.save();
        g.rotate(leaf * 0.67);
        g.beginPath();
        g.moveTo(0, 0);
        g.bezierCurveTo(-15, -11, -5, -32, 1, -44);
        g.bezierCurveTo(12, -29, 13, -12, 0, 0);
        g.fill();
        g.restore();
      }
      g.restore();
    }
    g.restore();
  }
  g.restore();
}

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
  const { rarity } = character;
  const accent = rarity ? accents[rarity.name][theme] : colors.label;
  const mythic = rarity?.name === "Mythic";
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

  function sparkle(x: number, y: number, size: number, color: string) {
    g.fillStyle = color;
    g.beginPath();
    for (let i = 0; i < 8; i++) {
      const radius = i % 2 === 0 ? size : size / 4;
      g.lineTo(x + radius * Math.cos(i * Math.PI / 4), y + radius * Math.sin(i * Math.PI / 4));
    }
    g.fill();
  }

  // Preserve the handle's case and proportions, even for a 39-character GitHub name.
  function heading(value: string, x: number, y: number, maxWidth: number, size: number,
    align: "left" | "center" = "center", color = colors.ink) {
    font("Bricolage Grotesque", size);
    const fitted = Math.min(size, Math.floor(size * maxWidth / g.measureText(value).width));
    font("Bricolage Grotesque", fitted);
    text(value, x, y + fitted * 0.34, maxWidth, color, align);
    return fitted;
  }

  const paper = g.createLinearGradient(0, 0, 0, height);
  paper.addColorStop(0, dark ? "#090c24" : "#f4f5f9");
  paper.addColorStop(1, dark ? "#182369" : "#eef0fb");
  g.fillStyle = paper;
  g.fillRect(0, 0, width, height);
  glow(0, 0, width * 0.8, dark ? "#b9a8ff1c" : "#cdbdf660");
  glow(width, 0, width * 0.7, dark ? "#ff9ec70f" : "#bfd8ff80");
  glow(width * 0.2, height, width * 0.7, `${accent}${dark ? "34" : "18"}`);

  const margin = wide ? 80 : 84;
  const header = wide ? 76 : 102;
  const footer = wide ? 860 : 1870;
  font("Departure Mono", wide ? 22 : 26);
  text("TOKSCALE", margin, header, 160, colors.ink, "left");
  text("WRAPPED", width - margin, header, 160, colors.label, "right");
  if (mythic) {
    const foil = g.createLinearGradient(0, 0, width, height);
    foil.addColorStop(0, "#ffcb72");
    foil.addColorStop(0.34, "#c4a3ff");
    foil.addColorStop(0.65, "#80daff");
    foil.addColorStop(1, "#ffd582");
    g.strokeStyle = foil;
    g.lineWidth = 5;
    g.beginPath();
    g.roundRect(16, 16, width - 32, height - 32, 32);
    g.stroke();
    sparkle(width / 2, header - 8, 19, accent);
    for (const sign of [-1, 1]) sparkle(width / 2 + sign * 40, header - 8, 10, accent);
  }
  font("Departure Mono", wide ? 22 : 28);
  g.letterSpacing = "0px";
  text(`${new URL(getPublicOrigin()).host}/u/${stats.username}`, margin, footer, width - 2 * margin - 290, colors.ink, "left");
  font("Departure Mono", wide ? 16 : 21);
  text("DESIGN BY SLOPIE", width - margin, footer, 268, colors.label, "right");

  const cx = wide ? 368 : width / 2;
  const cy = wide ? 508 : 746;
  const yearWidth = wide ? 460 : 606;
  const size = wide ? 472 : 480;
  // The crown fills the Overlord artwork. Other emblems have wider transparent margins.
  const emblemSize = character.id === "overlord" ? size : size * 1.18;
  g.drawImage(hero, cx - yearWidth / 2, wide ? 65 : 90, yearWidth, yearWidth * hero.height / hero.width);
  glow(cx, cy, size * 0.78, `${accent}${dark ? "56" : "2a"}`);
  if (mythic) drawLaurels(g, cx, cy, size);
  g.drawImage(emblem, cx - emblemSize / 2, cy - emblemSize / 2, emblemSize, emblemSize);
  for (const [x, y, r] of [[-0.59, -0.65, 7], [0.55, -0.53, 9], [-0.53, -0.18, 13], [0.53, 0.08, 6], [-0.60, 0.25, 6], [0.57, 0.37, 12]]) {
    if (wide || y > -0.5) sparkle(cx + x * size, cy + y * size, r, `${accent}aa`);
  }

  const titleX = wide ? 710 : cx;
  const align = wide ? "left" : "center";
  const titleSize = heading(
    `@${stats.username}`, titleX, wide ? 146 : 455, wide ? 820 : 932, wide ? 110 : 126, align,
  );
  const labelSize = Math.min(titleSize * 0.8, wide ? 54 : 64);
  heading(character.name, cx, wide ? 770 : 1010, wide ? 560 : 860, labelSize, "center", accent);
  font("Geist", wide ? 27 : 34);
  text(character.line, titleX, wide ? 240 : 1090, wide ? 806 : 900, colors.label, align);

  const tags: string[] = [];
  if (rarity) tags.push(rarity.name);
  if (rarity?.topPercent) tags.push(`Top ${rarity.topPercent}%`);
  if (stats.rank !== null) {
    const count = stats.rankedUsers ? ` of ${stats.rankedUsers.toLocaleString("en-US")}` : "";
    tags.push(`#${stats.rank.toLocaleString("en-US")}${count}`);
  } else {
    tags.push("Unranked");
  }
  const tagSize = wide ? 21 : 26;
  font("Departure Mono", tagSize);
  const pills = tags.map((tag) => tag.toUpperCase());
  const widths = pills.map((tag) => g.measureText(tag).width + tagSize * 1.8);
  const gap = tagSize * 0.6;
  const pillsWidth = widths.reduce((a, b) => a + b) + gap * (tags.length - 1);
  let left = wide ? titleX : (width - pillsWidth) / 2;
  const top = wide ? 269 : 1134;
  pills.forEach((tag, i) => {
    const filled = i === 0 && rarity !== null;
    box(left, top, widths[i], tagSize * 2.1, tagSize, filled ? accent : colors.chip);
    text(tag, left + widths[i] / 2, top + tagSize * 1.4, widths[i], filled ? colors.onAccent : colors.ink);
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
  const captionY = divider + (wide ? 29 : 44);
  text("DAILY TOKENS", x + pad, captionY, w * 0.3, colors.label, "left");
  text(`MILESTONE: ${tokenTier(stats.tokens).toUpperCase()}`, x + w - pad, captionY, w * 0.57, colors.label, "right");
  const offset = new Date(WRAPPED_RANGE.start).getUTCDay();
  const cell = (w - 2 * pad) / Math.ceil((stats.counts.length + offset) / 7);
  stats.counts.forEach((tokens, i) => {
    const col = Math.floor((i + offset) / 7);
    const day = (i + offset) % 7;
    const px = x + pad + (col + 0.5) * cell;
    const py = divider + (wide ? 42 : 64) + (day + 0.5) * cell;
    g.beginPath();
    if (tokens > 0) {
      g.fillStyle = accent;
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
