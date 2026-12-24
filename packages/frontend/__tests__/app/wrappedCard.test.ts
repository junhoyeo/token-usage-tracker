import { loadImage } from "@napi-rs/canvas";
import { describe, expect, it, vi } from "vitest";
import { GET } from "@/app/u/[username]/wrapped/2026/card/route";
import { getCharacter, tokenTier } from "@/lib/wrapped/character";
import { getRarity } from "@/lib/wrapped/rarity";
import type { WrappedStats } from "@/lib/wrapped/stats";

const load = vi.hoisted(() => vi.fn());
vi.mock("@/lib/wrapped/load", () => ({ loadWrapped: load }));

const stats: WrappedStats = {
  username: "ada", tokens: 60, cost: 0.05, rank: null, rankedUsers: null, activeDays: 3,
  longestStreak: 3, biggestDay: 20, agentCount: 2,
  counts: Array.from({ length: 365 }, (_, i) => i < 3 ? 20 : 0),
};

function request(query = "") {
  return GET(new Request(`https://tokscale.ai/u/ada/wrapped/2026/card${query}`), {
    params: Promise.resolve({ username: "ada" }),
  });
}

describe("Wrapped characters", () => {
  it.each([
    [1, "Legendary", "overlord"],
    [27, "Legendary", "overlord"],
    [28, "Epic", "machine"],
    [137, "Rare", "architect"],
    [408, "Uncommon", "collector"],
    [951, "Common", "speedrunner"],
  ] as const)("assigns rank %i to %s and its mascot", (rank, tier, id) => {
    const profile = { ...stats, rank, rankedUsers: 2715 };
    const character = getCharacter(profile);
    expect(character.rarity?.name).toBe(tier);
    expect(character.id).toBe(id);
    expect(getCharacter({ ...profile, tokens: 80_000_000_000, agentCount: 12, longestStreak: 90 }).id).toBe(id);
  });

  it("does not imply Common when the user is unranked or the cohort is missing", () => {
    expect(getCharacter(stats)).toMatchObject({ id: "slopie", rarity: null });
    expect(getCharacter({ ...stats, rank: 1 })).toMatchObject({ id: "slopie", rarity: null });
  });

  it("only claims a weekend streak when the streak guarantees one", () => {
    const epic = { ...stats, rank: 92, rankedUsers: 2715 };
    expect(getCharacter({ ...epic, longestStreak: 1 }).line).toBe("Longest streak: 1 day.");
    expect(getCharacter({ ...epic, longestStreak: 120 }).line).toContain("Weekends included");
  });
});

describe("Wrapped rarity", () => {
  const rankedUsers = 2715;

  it("uses rounded cumulative cutoffs and counts the podium inside Legendary", () => {
    const standings = Array.from({ length: rankedUsers }, (_, index) =>
      getRarity({ rank: index + 1, rankedUsers }),
    );
    const counts: Record<string, number> = {};
    for (const tier of standings) {
      if (tier) counts[tier.name] = (counts[tier.name] ?? 0) + 1;
    }
    expect(counts).toEqual({ Legendary: 27, Epic: 109, Rare: 271, Uncommon: 543, Common: 1765 });
    expect(standings.slice(0, 4).map((tier) => tier?.mythic)).toEqual([true, true, true, false]);
    expect(standings[26]?.name).toBe("Legendary");
    expect(standings[27]?.name).toBe("Epic");
    expect(standings[135]?.name).toBe("Epic");
    expect(standings[136]?.name).toBe("Rare");
  });

  it("updates the mascot with the annual tier but keeps the same token milestone", () => {
    const profile = { ...stats, tokens: 80_000_000_000, agentCount: 6, rank: 92, rankedUsers };
    expect(getCharacter(profile).name).toBe("The Machine");
    expect(getRarity(profile)).toEqual({ name: "Epic", topPercent: 5, mythic: false });
    const larger = { ...profile, rankedUsers: 10_000 };
    expect(getCharacter(larger).name).toBe("The Overlord");
    expect(tokenTier(profile.tokens)).toBe("The Singularity");
    expect(tokenTier(larger.tokens)).toBe(tokenTier(profile.tokens));
    expect(getRarity(larger)?.name).toBe("Legendary");
  });

  it("handles small and missing cohorts without implying a false percentile", () => {
    expect(getRarity({ rank: 2, rankedUsers: 10 })).toEqual({ name: "Legendary", topPercent: null, mythic: true });
    expect(getRarity({ rank: null, rankedUsers })).toBeNull();
    expect(getRarity({ rank: 1, rankedUsers: null })).toBeNull();
    expect(getRarity({ rank: 12, rankedUsers: 11 })).toBeNull();
  });
});

describe("Wrapped card route", () => {
  it.each([
    ["", 1600, 900, 1],
    ["?format=story&theme=light", 1080, 1920, 92],
    ["?theme=light", 1600, 900, null],
  ] as const)("renders a JPEG from bundled assets: %s", async (query, width, height, rank) => {
    load.mockResolvedValueOnce({ kind: "data", stats: { ...stats, rank, rankedUsers: 2715 } });
    const response = await request(query);
    expect(response.status).toBe(200);
    expect(response.headers.get("Content-Type")).toBe("image/jpeg");
    expect(response.headers.get("Cache-Control")).toContain("no-store");
    const jpeg = Buffer.from(await response.arrayBuffer());
    const image = await loadImage(jpeg);
    expect([image.width, image.height]).toEqual([width, height]);
  });

  it("preserves format and theme across a profile rename", async () => {
    load.mockResolvedValueOnce({ kind: "redirect", username: "al", status: 307 });
    const response = await request("?format=story&theme=light");
    expect(response.status).toBe(307);
    expect(response.headers.get("Location")).toBe("/u/al/wrapped/2026/card?format=story&theme=light");
  });

  it("rejects unsupported variants and doesn't produce a card for an empty or missing profile", async () => {
    expect((await request("?theme=blue")).status).toBe(400);
    expect((await request("?format=custom")).status).toBe(400);
    load.mockResolvedValueOnce({ kind: "empty", username: "ada" });
    expect((await request()).status).toBe(404);
    load.mockResolvedValueOnce({ kind: "notFound" });
    expect((await request()).status).toBe(404);
  });
});
