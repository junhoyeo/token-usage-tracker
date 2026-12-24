import { agentRef } from "@/lib/explore/modelMeta";
import type { PublicProfilePageResult } from "@/lib/publicProfileData";

export interface WrappedStats {
  username: string;
  tokens: number;
  cost: number;
  rank: number | null;
  rankedUsers: number | null;
  activeDays: number;
  longestStreak: number;
  biggestDay: number;
  peakDate: string | null;
  visibleTools: readonly string[];
  counts: number[];
}

export const WRAPPED_RANGE = { start: "2026-01-01", end: "2026-12-31" };

// Match the star on the calendar: the first positive maximum in UTC day order.
export function peakDay(counts: number[]) {
  const tokens = Math.max(0, ...counts);
  if (!tokens) return null;
  const index = counts.indexOf(tokens);
  const date = new Date(WRAPPED_RANGE.start);
  date.setUTCDate(date.getUTCDate() + index);
  const label = date.toLocaleDateString("en-US", { timeZone: "UTC", month: "short", day: "numeric" });
  return { index, tokens, label };
}

type PublicProfile = Extract<PublicProfilePageResult, { kind: "data" }>["data"];

export function getWrappedStats(profile: PublicProfile): WrappedStats {
  const { user, stats, clients, contributions } = profile;
  const days = new Map(contributions.map((day) => [day.date, day.totals]));
  const counts: number[] = [];
  let streak = 0;
  let longestStreak = 0;

  const date = new Date(WRAPPED_RANGE.start);
  const end = new Date(WRAPPED_RANGE.end);
  for (; date <= end; date.setUTCDate(date.getUTCDate() + 1)) {
    const day = days.get(date.toISOString().slice(0, 10));
    counts.push(day?.tokens ?? 0);
    // Match the public profile's active days, including cost-only usage.
    streak = day && (day.tokens > 0 || day.cost > 0) ? streak + 1 : 0;
    longestStreak = Math.max(longestStreak, streak);
  }

  const peak = peakDay(counts);
  return {
    username: user.username,
    tokens: stats.totalTokens,
    cost: stats.totalCost,
    rank: user.rank,
    rankedUsers: user.rank === null ? null : user.rankedUsers ?? null,
    activeDays: stats.activeDays,
    longestStreak,
    biggestDay: peak?.tokens ?? 0,
    peakDate: peak?.label ?? null,
    // The custom profile lists distinct visible clients, while totals retain hidden usage.
    visibleTools: clients.map(client => agentRef(client).name),
    counts,
  };
}
