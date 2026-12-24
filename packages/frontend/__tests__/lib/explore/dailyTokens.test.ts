import { describe, expect, it } from "vitest";
import { buildDailyTokens } from "@/lib/explore/rollup";
import { getRollingYearRange } from "@/lib/reportingPeriods";

describe("daily tokens", () => {
  it("covers the profile's rolling year with a zero for each day without usage", () => {
    const daily = buildDailyTokens([{ date: "2026-12-01", tokens: 5 }, { date: "2025-01-01", tokens: 9 }], "2026-12-22")!;
    expect({ start: daily.start, end: daily.end }).toEqual(getRollingYearRange(new Date("2026-12-22T00:00:00Z")));
    expect(daily.tokens).toHaveLength(366);
    expect(daily.tokens.filter((tokens) => tokens > 0)).toEqual([5]);
  });

  it("ends on a day that is ahead of UTC", () => {
    expect(buildDailyTokens([{ date: "2026-12-23", tokens: 5 }], "2026-12-22")!.end).toBe("2026-12-23");
  });

  it("is null without usage in the year", () => {
    expect(buildDailyTokens([{ date: "2024-01-01", tokens: 5 }], "2026-12-22")).toBeNull();
    expect(buildDailyTokens([], "2026-12-22")).toBeNull();
  });
});
