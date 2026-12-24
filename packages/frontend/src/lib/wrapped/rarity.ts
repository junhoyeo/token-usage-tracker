import type { WrappedStats } from "./stats";

const tiers = [
  { name: "Legendary", topPercent: 1 },
  { name: "Epic", topPercent: 5 },
  { name: "Rare", topPercent: 15 },
  { name: "Uncommon", topPercent: 35 },
] as const;

export function getRarity({ rank, rankedUsers }: Pick<WrappedStats, "rank" | "rankedUsers">) {
  if (!rank || !rankedUsers || rank < 1 || rank > rankedUsers) return null;

  // Round cumulative boundaries, not each tier's size, so no ranks overlap or go missing.
  const tier = tiers.find(({ topPercent }) => rank <= Math.round(rankedUsers * topPercent / 100));
  // Reserve the podium for Mythic even on a small self-hosted leaderboard.
  const mythic = rank <= 3;
  return {
    name: mythic ? "Legendary" : tier?.name ?? "Common",
    topPercent: mythic && tier?.name !== "Legendary" ? null : tier?.topPercent ?? null,
    mythic,
  } as const;
}
