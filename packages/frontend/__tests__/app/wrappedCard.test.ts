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
  it("prioritizes sustained and multi-agent use over a single big day", () => {
    const burst = { ...stats, biggestDay: stats.tokens / 2 };
    const many = { ...burst, agentCount: 4 };
    const regular = { ...many, longestStreak: 30 };
    expect(getCharacter(stats).id).toBe("architect");
    expect(getCharacter(burst).id).toBe("speedrunner");
    expect(getCharacter(many).id).toBe("collector");
    expect(getCharacter(regular).id).toBe("machine");
    const heavy = { ...regular, tokens: 50_000_000_000 };
    expect(tokenTier(heavy.tokens)).toBe("The Singularity");
    expect(getCharacter(heavy).id).toBe("machine");
    expect(getCharacter({ ...heavy, agentCount: 5 }).id).toBe("overlord");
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

  it("keeps the character independent of rank as the leaderboard grows", () => {
    const profile = { ...stats, tokens: 80_000_000_000, agentCount: 6, rank: 92, rankedUsers };
    expect(getCharacter(profile).name).toBe("The Overlord");
    expect(getRarity(profile)).toEqual({ name: "Epic", topPercent: 5, mythic: false });
    const larger = { ...profile, rankedUsers: 10_000 };
    expect(getCharacter(larger)).toEqual(getCharacter(profile));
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
    ["", 1600, 900],
    ["?format=story&theme=light", 1080, 1920],
  ] as const)("renders a JPEG from bundled assets: %s", async (query, width, height) => {
    load.mockResolvedValueOnce({ kind: "data", stats });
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
