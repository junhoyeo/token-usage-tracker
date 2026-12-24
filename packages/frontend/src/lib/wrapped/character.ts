import type { WrappedStats } from "./stats";

// Slopie's original token tiers. Characters instead use public activity, never prompts.
const SINGULARITY = 50_000_000_000;

export function tokenTier(tokens: number) {
  if (tokens >= SINGULARITY) return "The Singularity";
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

export function getCharacter({ tokens, longestStreak, agentCount, biggestDay }: WrappedStats) {
  if (tokens >= SINGULARITY && agentCount >= 5) {
    return {
      id: "overlord", name: "The Overlord", rarity: "Legendary",
      line: `an army of agents and ${compactTokens(tokens)} tokens. bow.`,
    };
  }
  if (longestStreak >= 30) {
    return {
      id: "machine", name: "The Machine", rarity: "Epic",
      line: `${longestStreak} days in a row. touch grass (after this).`,
    };
  }
  if (agentCount >= 4) {
    return {
      id: "collector", name: "The Collector", rarity: "Rare",
      line: `${agentCount} coding agents. who needs a favorite?`,
    };
  }
  if (tokens > 0 && biggestDay >= tokens / 2) {
    return {
      id: "speedrunner", name: "The Speedrunner", rarity: "Rare",
      line: `${compactTokens(biggestDay)} tokens in one day. no warmup.`,
    };
  }
  return {
    id: "architect", name: "The Architect", rarity: "Common",
    line: "one day at a time. one build at a time.",
  };
}
