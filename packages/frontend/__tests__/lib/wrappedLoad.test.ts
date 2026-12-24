import { describe, expect, it, vi } from "vitest";
import { loadWrapped } from "@/lib/wrapped/load";
import { peakDay } from "@/lib/wrapped/stats";

const generation = vi.hoisted(() => vi.fn(async () => "23"));
vi.mock("@/lib/explore/revision", () => ({ getExploreCacheGeneration: generation }));
const loadProfile = vi.hoisted(() => vi.fn());
vi.mock("@/lib/publicProfileData", () => ({ loadPublicProfileForPage: loadProfile }));

describe("peakDay", () => {
  it("selects the first tied peak and leaves a zero-token calendar undated", () => {
    expect(peakDay([0, 9, 0, 9])).toEqual({ index: 1, tokens: 9, label: "Jan 2" });
    expect(peakDay([0, 0])).toBeNull();
  });
});

describe("loadWrapped", () => {
  it("uses the annual public totals, filtered clients and rank, with a complete UTC calendar", async () => {
    loadProfile.mockResolvedValueOnce({
      kind: "data",
      data: {
        user: { username: "Ada", rank: 17, rankedUsers: 850 },
        stats: { totalTokens: 60, totalCost: 1.2345, activeDays: 4 },
        clients: ["codex"],
        hiddenUsage: { tokens: 50, cost: 1 },
        contributions: [
          { date: "2026-01-01", totals: { tokens: 10, cost: 0 } },
          { date: "2026-02-28", totals: { tokens: 0, cost: 0.2345 } },
          { date: "2026-03-01", totals: { tokens: 30, cost: 1 } },
          { date: "2026-12-31", totals: { tokens: 20, cost: 0 } },
        ],
      },
    });
    const result = await loadWrapped("Ada");
    expect(loadProfile).toHaveBeenCalledWith("Ada", "custom", {
      start: "2026-01-01",
      end: "2026-12-31",
    }, "23");
    const counts = Array(365).fill(0);
    counts[0] = 10;
    counts[59] = 30;
    counts[364] = 20;
    expect(result).toEqual({
      kind: "data",
      stats: {
        username: "Ada",
        tokens: 60,
        cost: 1.2345,
        rank: 17,
        rankedUsers: 850,
        activeDays: 4,
        longestStreak: 2,
        biggestDay: 30,
        peakDate: "Mar 1",
        visibleTools: ["Codex CLI"],
        counts,
      },
    });
  });

  it("keeps an unranked profile with only hidden usage and no visible tools", async () => {
    loadProfile.mockResolvedValueOnce({
      kind: "data",
      data: {
        user: { username: "Ada", rank: null },
        stats: { totalTokens: 50, totalCost: 1, activeDays: 1 },
        clients: [],
        hiddenUsage: { tokens: 50, cost: 1 },
        contributions: [{ date: "2026-05-01", totals: { tokens: 50, cost: 1 } }],
      },
    });
    await expect(loadWrapped("Ada")).resolves.toMatchObject({
      kind: "data",
      stats: { rank: null, rankedUsers: null, visibleTools: [], tokens: 50, cost: 1 },
    });
  });

  it("preserves a cached annual rank without inventing a population", async () => {
    loadProfile.mockResolvedValueOnce({
      kind: "data",
      data: {
        user: { username: "Ada", rank: 7 },
        stats: { totalTokens: 50, totalCost: 1, activeDays: 1 },
        clients: ["codex"],
        contributions: [{ date: "2026-05-01", totals: { tokens: 50, cost: 1 } }],
      },
    });
    await expect(loadWrapped("Ada")).resolves.toMatchObject({
      kind: "data",
      stats: { rank: 7, rankedUsers: null },
    });
  });

  it("distinguishes a year without activity from an unknown user", async () => {
    loadProfile.mockResolvedValueOnce({
      kind: "data",
      data: { user: { username: "Ada" }, stats: { activeDays: 0 } },
    });
    await expect(loadWrapped("Ada")).resolves.toEqual({ kind: "empty", username: "Ada" });
    loadProfile.mockResolvedValueOnce({ kind: "error", status: 404 });
    await expect(loadWrapped("unknown")).resolves.toEqual({ kind: "notFound" });
  });

  it.each([307, 308])("preserves a %i canonical redirect", async (status) => {
    const redirect = { kind: "redirect", username: "Ada", status };
    loadProfile.mockResolvedValueOnce(redirect);
    await expect(loadWrapped("old")).resolves.toEqual(redirect);
  });

  it("does not serve cached usage if checking for privacy changes fails", async () => {
    generation.mockRejectedValueOnce(new Error("unavailable"));
    const previousCalls = loadProfile.mock.calls.length;
    await expect(loadWrapped("Ada")).rejects.toThrow("unavailable");
    expect(loadProfile).toHaveBeenCalledTimes(previousCalls);
  });

  it("does not treat a profile service failure as a missing account", async () => {
    loadProfile.mockResolvedValueOnce({ kind: "error", status: 500 });
    await expect(loadWrapped("Ada")).rejects.toThrow("Failed to load public profile");
  });
});
