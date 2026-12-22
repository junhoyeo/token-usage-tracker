import { describe, expect, it } from "vitest";
import { dayGrid, dayLevel } from "@/components/home/dayGrid";
import { fixtureDailyTokens } from "@/lib/explore/fixtures";

const cells = (path: string) => [...path.matchAll(/h(\d+)/g)].reduce((sum, [, length]) => sum + Number(length), 0);

describe("day grid", () => {
  const daily = fixtureDailyTokens();
  const grid = dayGrid(daily);

  it("draws every day once, and the days without usage apart", () => {
    const levels = grid.halves.map((half) => half.levels.map(cells));
    expect(levels.flat().reduce((sum, n) => sum + n, 0)).toBe(daily.tokens.length);
    expect(levels.reduce((sum, half) => sum + half[0], 0)).toBe(daily.tokens.filter((tokens) => tokens === 0).length);
  });

  it("labels each month once, in order", () => {
    const months = grid.halves.flatMap((half) => half.months.map((month) => month.label));
    expect(new Set(months).size).toBe(months.length);
    expect(months.length).toBeGreaterThanOrEqual(11);
  });

  it("keeps any usage apart from none", () => {
    expect(dayLevel(0, 100)).toBe(0);
    expect(dayLevel(1, 1e12)).toBe(1);
    expect(dayLevel(100, 100)).toBe(6);
  });
});
