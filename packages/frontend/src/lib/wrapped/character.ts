import { getRarity } from "./rarity";
import type { WrappedStats } from "./stats";

// Token milestones are independent of the annual leaderboard.
export function tokenTier(tokens: number) {
  if (tokens >= 50_000_000_000) return "The Singularity";
  if (tokens >= 20_000_000_000) return "Final Boss";
  if (tokens >= 10_000_000_000) return "Token Tycoon";
  if (tokens >= 1_000_000_000) return "Token Billionaire";
  if (tokens >= 100_000_000) return "Regular";
  return "Tourist";
}

const compact = new Intl.NumberFormat("en-US", {
  notation: "compact",
  maximumSignificantDigits: 3,
});

export function compactTokens(tokens: number) {
  return compact.format(tokens);
}

export function getCharacter(stats: Omit<WrappedStats, "counts">) {
  const rarity = getRarity(stats);
  const { tokens, longestStreak, agentCount, biggestDay, activeDays } = stats;
  const days = activeDays === 1 ? "day" : "days";
  const summary = `${compactTokens(tokens)} ${tokens === 1 ? "token" : "tokens"} across ${activeDays} active ${days}.`;

  // A hidden rank or a cached profile without a cohort must not imply a tier.
  if (!rarity) return { id: "slopie", name: "Slopie", line: summary, rarity };

  switch (rarity.name) {
    case "Mythic":
    case "Legendary":
      return { id: "overlord", name: "The Overlord", line: summary, rarity };
    case "Epic":
      return {
        id: "machine", name: "The Machine", rarity,
        line: longestStreak >= 7
          ? `${longestStreak} days in a row. Weekends included.`
          : `Longest streak: ${longestStreak} ${longestStreak === 1 ? "day" : "days"}.`,
      };
    case "Rare":
      return {
        id: "architect", name: "The Architect", rarity,
        line: `You built on ${activeDays} ${days} this year.`,
      };
    case "Uncommon":
      return {
        id: "collector", name: "The Collector", rarity,
        line: agentCount > 0
          ? `${agentCount} coding ${agentCount === 1 ? "agent" : "agents"} in your lineup.`
          : summary,
      };
    case "Common":
      return {
        id: "speedrunner", name: "The Speedrunner", rarity,
        line: `${compactTokens(biggestDay)} ${biggestDay === 1 ? "token" : "tokens"} in a single day.`,
      };
  }
}
