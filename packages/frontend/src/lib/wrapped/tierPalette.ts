import type { Tier } from "./rarity";

// Five positive daily usage levels, quietest first. The brightest (dark
// theme) or deepest (light theme) color also supplies the tier lettering.
type Ramp = readonly [string, string, string, string, string];
type Palette = { tint: string; dark: Ramp; light: Ramp };

const palettes = {
  Mythic: {
    tint: "#f7d384",
    dark: ["#735a40", "#a48150", "#d8ad65", "#f6d58a", "#ffedbf"],
    light: ["#f4e6c7", "#e7c983", "#d5a34b", "#b57c25", "#805414"],
  },
  Legendary: {
    tint: "#ecac51",
    dark: ["#75503d", "#a36a36", "#d9913d", "#f7b74e", "#ffda8c"],
    light: ["#f6dec2", "#ebba78", "#da8f37", "#ba6819", "#894409"],
  },
  Epic: {
    tint: "#bb99ff",
    dark: ["#584777", "#8064b4", "#a284e2", "#c6a7ff", "#e4d6ff"],
    light: ["#dcd3f6", "#bda9ec", "#9a7ed7", "#7c5ac0", "#573892"],
  },
  Rare: {
    tint: "#62c9fc",
    dark: ["#355887", "#427ebc", "#64ace4", "#93d5ff", "#c9ebff"],
    light: ["#c6def6", "#91bfeb", "#599bdc", "#3376b3", "#205786"],
  },
  Uncommon: {
    tint: "#7dd5ac",
    dark: ["#345f5c", "#438d78", "#62b992", "#8edeb4", "#c7f3d7"],
    light: ["#c6e7d7", "#91cfb1", "#5eaf8a", "#33845e", "#205e48"],
  },
  Common: {
    tint: "#b2abcf",
    dark: ["#514e72", "#706d97", "#9491bc", "#b9b5d8", "#e1def5"],
    light: ["#d9d8e8", "#b6b4d0", "#9391b4", "#706d94", "#514e73"],
  },
} as const satisfies Record<Tier, Palette>;

const unranked: Palette = {
  tint: "#a1b7d7",
  dark: ["#435887", "#597bbc", "#78ace3", "#9fdaff", "#efc5f9"],
  light: ["#c2d2e9", "#9fb8d8", "#7d99c1", "#607fa9", "#3d4c73"],
};

export function tierPalette(tier: Tier | undefined): Palette {
  return tier ? palettes[tier] : unranked;
}
