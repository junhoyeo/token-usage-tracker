import { createCanvas, loadImage } from "@napi-rs/canvas";
import { describe, expect, it, vi } from "vitest";
import { GET } from "@/app/u/[username]/wrapped/2026/card/route";
import { printedProfileUrl } from "@/lib/wrapped/card";
import { tierPalette } from "@/lib/wrapped/tierPalette";
import { capsuleStyle } from "@/lib/wrapped/insignia";
import { activityLevels, drawActivity } from "@/lib/wrapped/activity";
import { getCharacter } from "@/lib/wrapped/character";
import { getRarity } from "@/lib/wrapped/rarity";
import type { WrappedStats } from "@/lib/wrapped/stats";

const load = vi.hoisted(() => vi.fn());
vi.mock("@/lib/wrapped/load", () => ({ loadWrapped: load }));

const stats: WrappedStats = {
  username: "ada", tokens: 60, cost: 0.05, rank: null, rankedUsers: null, activeDays: 3,
  longestStreak: 3, biggestDay: 20, peakDate: "Jan 1", visibleTools: ["Claude Code", "Codex CLI"],
  counts: Array.from({ length: 365 }, (_, i) => i < 3 ? 20 : 0),
};

function request(query = "") {
  return GET(new Request(`https://tokscale.ai/u/ada/wrapped/2026/card${query}`), {
    params: Promise.resolve({ username: "ada" }),
  });
}

describe("Wrapped characters", () => {
  it.each([
    [27, "Mythic", "overlord"],
    [28, "Legendary", "overlord"],
    [136, "Legendary", "overlord"],
    [137, "Epic", "machine"],
    [272, "Epic", "machine"],
    [273, "Rare", "architect"],
    [408, "Uncommon", "collector"],
    [951, "Common", "speedrunner"],
  ] as const)("assigns rank %i to %s and its original mascot", (rank, tier, id) => {
    const profile = { ...stats, rank, rankedUsers: 2715 };
    const character = getCharacter(profile);
    expect(character.rarity?.name).toBe(tier);
    expect(character.id).toBe(id);
    expect(getCharacter({ ...profile, activeDays: 340, longestStreak: 20 }).id).toBe(id);
    expect(character).not.toHaveProperty("quote");
  });

  it("uses Slopie without a tier for a hidden rank or missing cohort", () => {
    expect(getCharacter(stats)).toMatchObject({ id: "slopie", rarity: null });
    expect(getCharacter({ ...stats, rank: 1 })).toMatchObject({ id: "slopie", rarity: null });
  });
});

describe("Printed profile URL", () => {
  it("keeps a short handle and ellipsizes only the printed long handle", () => {
    expect(printedProfileUrl("tokscale.ai", "amber-otter", () => true)).toBe("tokscale.ai/u/amber-otter");
    const full = "a-very-long-username-with-39-characters";
    expect(printedProfileUrl("tokscale.ai", full, () => true)).toBe("tokscale.ai/u/a-very-long-usernam…");
    expect(printedProfileUrl("tokscale.ai", full, text => text.length <= 26)).toBe("tokscale.ai/u/a-very-long…");
  });
});

describe("Wrapped activity", () => {
  const chart = { x: 0, y: 10, width: 742, height: 126, axisY: 156, dark: true, accent: "#eef", label: "#fff" };
  it("keeps all days in one compact 53-week grid with quarter labels", () => {
    const g = createCanvas(800, 160).getContext("2d");
    const labels = vi.spyOn(g, "fillText");
    const dots = vi.spyOn(g, "arc");
    drawActivity(g, Array(365).fill(0), chart);
    expect(labels.mock.calls.map(([label]) => label)).toEqual(["JAN", "APR", "JUL", "OCT"]);
    expect(dots).toHaveBeenCalledTimes(365);
    // Jan 1 and Dec 31 are Thursdays, 52 weeks apart.
    expect(dots.mock.calls[0].slice(0, 2)).toEqual([7, 91]);
    expect(dots.mock.calls[364].slice(0, 2)).toEqual([735, 91]);
  });

  it("uses the extra height for larger cells with gaps and keeps the peak on the axis", () => {
    const g = createCanvas(800, 160).getContext("2d");
    const cells = vi.spyOn(g, "roundRect");
    const labels = vi.spyOn(g, "fillText");
    drawActivity(g, Array(365).fill(1), chart);
    expect(cells).toHaveBeenCalledTimes(364); // The first peak is a star.
    const [x, y, width, height] = cells.mock.calls[0];
    expect(width).toBeGreaterThan(11);
    expect(height).toBeGreaterThan(14);
    expect(cells.mock.calls[1][1] - y - height).toBeGreaterThan(3);
    expect(cells.mock.calls[7][0] - x - width).toBeGreaterThan(2);
    expect(labels.mock.calls.at(-1)?.slice(0, 3)).toEqual(["PEAK JAN 1", chart.width, chart.axisY]);
  });

  it("shows quiet days even alongside a large outlier", () => {
    expect(activityLevels([0, 1, 2, 3, 4, 9000000])).toEqual([0, 1, 2, 3, 4, 5]);
  });
  it("keeps ties identical and handles empty or sparse calendars", () => {
    expect(activityLevels([0, 0])).toEqual([0, 0]);
    expect(activityLevels([10, 0, 10])).toEqual([5, 0, 5]);
    expect(activityLevels([0, 1])).toEqual([0, 5]);
  });
});

describe("Wrapped rarity", () => {
  const rankedUsers = 2715;

  it("reserves the crown for first place and distinguishes the six tier tints", () => {
    expect(capsuleStyle("Mythic", 1).first).toBe(true);
    expect(capsuleStyle("Mythic", 2).first).toBe(false);
    const tiers = ["Mythic", "Legendary", "Epic", "Rare", "Uncommon", "Common"] as const;
    expect(new Set(tiers.map(tier => capsuleStyle(tier, 2).tint)).size).toBe(tiers.length);
  });

  it.each(["dark", "light"] as const)("keeps all five heat levels in each tier's %s palette", theme => {
    const tiers = ["Mythic", "Legendary", "Epic", "Rare", "Uncommon", "Common"] as const;
    const colors = tiers.map(tier => {
      const ramp = tierPalette(tier)[theme];
      expect(new Set(ramp).size).toBe(5);
      const g = createCanvas(800, 160).getContext("2d");
      const counts = [1, 2, 3, 4, 5, ...Array(360).fill(0)];
      drawActivity(g, counts, {
        x: 0, y: 10, width: 742, height: 126, axisY: 156, label: "#fff", tier, dark: theme === "dark",
      });
      // Jan 1 starts on Thursday. Sample the first four levels before the peak star.
      for (let day = 0; day < 4; day++) {
        const x = day === 3 ? 21 : 7;
        const y = 19 + (4 + day) % 7 * 18;
        const pixel = g.getImageData(x, y, 1, 1).data;
        expect(Buffer.from(pixel.slice(0, 3)).toString("hex")).toBe(ramp[day].slice(1));
      }
      return ramp[4];
    });
    expect(new Set(colors).size).toBe(6);
  });

  it("rounds cumulative cutoffs and assigns every ranked account to one tier", () => {
    const standings = Array.from({ length: rankedUsers }, (_, index) =>
      getRarity({ rank: index + 1, rankedUsers }),
    );
    const counts: Record<string, number> = {};
    for (const tier of standings) {
      if (tier) counts[tier.name] = (counts[tier.name] ?? 0) + 1;
    }
    expect(counts).toEqual({ Mythic: 27, Legendary: 109, Epic: 136, Rare: 135, Uncommon: 543, Common: 1765 });
  });

  it("updates the mascot when the cohort changes the tier", () => {
    const profile = { ...stats, tokens: 80_000_000_000, rank: 92, rankedUsers };
    expect(getRarity(profile)).toEqual({ name: "Legendary", topPercent: 5 });
    expect(getRarity({ ...profile, rankedUsers: 10_000 })).toEqual({ name: "Mythic", topPercent: 1 });
    const smaller = { ...profile, rankedUsers: 1000 };
    expect(getCharacter(profile).id).toBe("overlord");
    expect(getCharacter(smaller).id).toBe("machine");
  });

  it("does not reserve fixed ranks in small cohorts or award a tier without a valid rank", () => {
    // 15% of 10 is 1.5, rounded to two accounts.
    expect(getRarity({ rank: 2, rankedUsers: 10 })).toEqual({ name: "Rare", topPercent: 15 });
    expect(getRarity({ rank: null, rankedUsers })).toBeNull();
    expect(getRarity({ rank: 1, rankedUsers: null })).toBeNull();
    expect(getRarity({ rank: 12, rankedUsers: 11 })).toBeNull();
  });
});

describe("Wrapped card route", () => {
  it.each([
    ["", 1600, 900, 1],
    ["", 1600, 900, 27],
    ["?format=story", 1080, 1920, 273],
    ["?format=story&theme=light&coat=plush", 1080, 1920, 408],
    ["?format=story&theme=light", 1080, 1920, 92],
    ["?coat=plush&format=story", 1080, 1920, 951],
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

  it.each([
    ["wide", 1280, 720],
    ["story", 720, 1280],
  ] as const)("offers a bounded %s WebP preview without changing downloads", async (format, width, height) => {
    load.mockResolvedValueOnce({ kind: "data", stats });
    const response = await request(`?format=${format}&preview=1`);
    expect(response.headers.get("Content-Type")).toBe("image/webp");
    expect(response.headers.get("Cache-Control")).toContain("no-store");
    const bytes = Buffer.from(await response.arrayBuffer());
    const image = await loadImage(bytes);
    expect([image.width, image.height]).toEqual([width, height]);
  });

  it("renders the same Plush card for both legacy style links and the canonical link", async () => {
    const images = [];
    for (const query of ["", "?coat=frost", "?coat=plush"]) {
      load.mockResolvedValueOnce({ kind: "data", stats });
      images.push(Buffer.from(await (await request(query)).arrayBuffer()));
    }
    expect(images[0].equals(images[1])).toBe(true);
    expect(images[0].equals(images[2])).toBe(true);
  });

  it("preserves format, theme and coat across a profile rename", async () => {
    load.mockResolvedValueOnce({ kind: "redirect", username: "al", status: 307 });
    const response = await request("?format=story&theme=light&coat=plush");
    expect(response.status).toBe(307);
    expect(response.headers.get("Location")).toBe("/u/al/wrapped/2026/card?format=story&theme=light&coat=plush");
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
