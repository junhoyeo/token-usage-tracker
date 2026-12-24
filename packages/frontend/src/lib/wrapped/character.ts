import { getRarity, type Tier } from "./rarity";
import type { WrappedStats } from "./stats";

const compact = new Intl.NumberFormat("en-US", {
  notation: "compact",
  maximumSignificantDigits: 3,
});

export function compactTokens(tokens: number) {
  return compact.format(tokens);
}

const overlord = { id: "overlord", name: "The Overlord" };
const characters = {
  Mythic: overlord,
  Legendary: overlord,
  Epic: { id: "machine", name: "The Machine" },
  Rare: { id: "architect", name: "The Architect" },
  Uncommon: { id: "collector", name: "The Collector" },
  Common: { id: "speedrunner", name: "The Speedrunner" },
} satisfies Record<Tier, { id: string; name: string }>;

export function getCharacter(stats: Omit<WrappedStats, "counts">) {
  const rarity = getRarity(stats);
  const role = rarity ? characters[rarity.name] : { id: "slopie", name: "Slopie" };
  return { ...role, rarity };
}
