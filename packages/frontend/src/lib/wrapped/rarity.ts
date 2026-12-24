import type { WrappedStats } from "./stats";

const tiers = [
  { name: "Mythic", topPercent: 1 },
  { name: "Legendary", topPercent: 5 },
  { name: "Epic", topPercent: 10 },
  { name: "Rare", topPercent: 15 },
  { name: "Uncommon", topPercent: 35 },
] as const;

export function getRarity({ rank, rankedUsers }: Pick<WrappedStats, "rank" | "rankedUsers">) {
  if (!rank || !rankedUsers || rank < 1 || rank > rankedUsers) return null;

  // Round cumulative boundaries, not each tier's size, so no ranks overlap or go missing.
  const tier = tiers.find(({ topPercent }) => rank <= Math.round(rankedUsers * topPercent / 100));
  return tier ?? { name: "Common", topPercent: null } as const;
}

export type Tier = NonNullable<ReturnType<typeof getRarity>>["name"];
