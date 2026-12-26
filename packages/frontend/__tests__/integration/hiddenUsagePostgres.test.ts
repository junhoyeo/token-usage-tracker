import { randomUUID } from "node:crypto";
import postgres from "postgres";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

// Public loaders wrap their queries in unstable_cache; outside a Next request
// run the queries directly.
vi.mock("next/cache", () => ({
  unstable_cache: (fn: () => unknown) => fn,
  revalidatePath: vi.fn(),
  revalidateTag: vi.fn(),
}));
const sessionCookies = vi.hoisted(() => new Map<string, { value: string }>());
vi.mock("next/headers", () => ({ cookies: async () => sessionCookies }));

import { GET as getSettings, PUT as putSettings } from "@/app/api/settings/hidden-usage/route";
import { GET as getProfile } from "@/app/api/users/[username]/route";
import { createSession } from "@/lib/auth/session";
import { getLeaderboardData, getUserRank } from "@/lib/leaderboard/getLeaderboard";
import { getGroupLeaderboardData } from "@/lib/groups/getGroupLeaderboard";
import { loadPublicProfileForPage } from "@/lib/publicProfileData";
import { computeCatalogEntries, computeFacts, computeUserTotals } from "@/lib/explore/db";
import { getSubmittedUsageEntries } from "@/lib/hiddenUsage/entries";
import type { ExploreWindow } from "@/lib/explore/window";

const enabled = process.env.HIDDEN_USAGE_DB_INTEGRATION === "1";

/**
 * Runs the public readers that honour `users.hidden_usage` against a migrated
 * PostgreSQL, so the cell predicates in lib/hiddenUsage/sql.ts are executed
 * rather than only rendered. Hiding is display only: no reader may name a
 * hidden client or model, and every total stays as submitted.
 *
 * `hider` submitted a local model under its own client (`lmstudio`, hidden as
 * a client) and a model under a visible client (`local-x` inside `claude`,
 * hidden as a model), plus a legacy `kilocode` row whose single cell is the
 * hidden `unknown` model. Only `opus` is named; 3,400 of 3,800 tokens are
 * hidden. Both users own dates in May 1998, before any real usage.
 */
describe.skipIf(!enabled)("hidden usage across public readers (PostgreSQL)", () => {
  const suffix = randomUUID().replaceAll("-", "").slice(0, 8);
  const githubIdBase = -1_500_000_000 - Number.parseInt(suffix.slice(0, 6), 16);
  const day1 = "1998-05-04";
  const day2 = "1998-05-05";
  const window: ExploreWindow = {
    period: "7d",
    start: day1,
    end: day2,
    previous: null,
    days: 2,
  };

  const ids = {
    hider: { user: randomUUID(), submission: randomUUID(), device: randomUUID(), username: `hide_hider_${suffix}` },
    plain: { user: randomUUID(), submission: randomUUID(), device: randomUUID(), username: `hide_plain_${suffix}` },
  };
  const groupId = randomUUID();

  const cell = (tokens: number, cost: number) => ({
    tokens,
    cost,
    input: tokens * 0.6,
    output: tokens * 0.4,
    cacheRead: 0,
    cacheWrite: 0,
    reasoning: 0,
    messages: 1,
  });

  const hiderDay1 = {
    lmstudio: { ...cell(1000, 0), models: { "qwen-mlx": cell(1000, 0) } },
    // Legacy shape under the hidden client: an empty map beside a `modelId`.
    LMSTUDIO: { ...cell(0, 0), models: {}, modelId: "secret-model" },
    claude: {
      ...cell(500, 5),
      models: { opus: cell(400, 4), "local-x": cell(100, 1) },
    },
  };
  // Stored with stray case and whitespace: every matcher must still fold it to `lmstudio`.
  const hiderDay2 = {
    " LMStudio": { ...cell(2000, 0), models: { "qwen-mlx": cell(2000, 0) } },
    kilocode: { ...cell(300, 0) },
  };
  const plainDay1 = { claude: { ...cell(450, 4.5), models: { opus: cell(450, 4.5) } } };

  const hiderHidden = { clients: ["lmstudio"], models: ["local-x", "unknown"] };

  let sql: ReturnType<typeof postgres>;

  beforeAll(async () => {
    if (!process.env.DATABASE_URL) throw new Error("DATABASE_URL is required");
    sql = postgres(process.env.DATABASE_URL, { max: 1, prepare: false });
    await sql.begin(async (tx) => {
      const rows = [
        { who: ids.hider, hidden: hiderHidden, days: [[day1, hiderDay1, 1500, 5], [day2, hiderDay2, 2300, 0]] as const },
        { who: ids.plain, hidden: null, days: [[day1, plainDay1, 450, 4.5]] as const },
      ];
      for (const [index, { who, hidden, days }] of rows.entries()) {
        const total = days.reduce((sum, [, , tokens]) => sum + tokens, 0);
        const cost = days.reduce((sum, [, , , dayCost]) => sum + dayCost, 0);
        await tx`INSERT INTO users (id, github_id, username, hidden_usage)
          VALUES (${who.user}, ${githubIdBase - index}, ${who.username}, ${hidden ? tx.json(hidden) : null})`;
        await tx`INSERT INTO submissions (id, user_id, total_tokens, total_cost, input_tokens, output_tokens, date_start, date_end, sources_used, models_used)
          VALUES (${who.submission}, ${who.user}, ${total}, ${cost}, ${total * 0.6}, ${total * 0.4}, ${day1}, ${days.at(-1)![0]},
            ${hidden ? ["lmstudio", "claude", "kilocode", "cursor"] : ["claude"]}, ${hidden ? ["qwen-mlx", "opus", "local-x", "legacy-model", "secret-model"] : ["opus"]})`;
        await tx`INSERT INTO submitted_devices (id, user_id, device_key) VALUES (${who.device}, ${who.user}, ${who.device})`;
        for (const [date, breakdown, tokens, dayCost] of days) {
          await tx`INSERT INTO daily_breakdown (submission_id, submitted_device_id, date, tokens, cost, input_tokens, output_tokens, source_breakdown)
            VALUES (${who.submission}, ${who.device}, ${date}, ${tokens}, ${dayCost}, ${tokens * 0.6}, ${tokens * 0.4}, ${tx.json(breakdown)})`;
        }
      }
      await tx`INSERT INTO groups (id, name, slug, created_by) VALUES (${groupId}, ${`hide ${suffix}`}, ${`hide-${suffix}`}, ${ids.plain.user})`;
      await tx`INSERT INTO group_members (group_id, user_id, role) VALUES (${groupId}, ${ids.plain.user}, 'owner'), (${groupId}, ${ids.hider.user}, 'member')`;
    });
  });

  afterAll(async () => {
    if (!sql) return;
    await sql`DELETE FROM groups WHERE id = ${groupId}`;
    await sql`DELETE FROM users WHERE id IN ${sql([ids.hider.user, ids.plain.user])}`;
    await sql.end();
  });

  const pick = <T extends { username: string }>(users: T[], who: { username: string }) =>
    users.find((user) => user.username === who.username);

  it("keeps unscoped totals and ranks as submitted", async () => {
    const board = await getLeaderboardData("custom", 1, 50, "tokens", "", day1, day2);
    expect(pick(board.users, ids.hider)).toMatchObject({ rank: 1, totalTokens: 3800, totalCost: 5 });
    expect(await getUserRank(ids.hider.username, "all")).toMatchObject({ totalTokens: 3800, totalCost: 5 });
  });

  it("never ranks a user under a hidden client or model in scoped searches", async () => {
    const scoped = async (search: string) =>
      pick((await getLeaderboardData("custom", 1, 50, "tokens", search, day1, day2)).users, ids.hider);

    expect(await scoped("client:lmstudio")).toBeUndefined();
    expect(await scoped("model:local-x")).toBeUndefined();
    expect(await scoped("model:qwen")).toBeUndefined();
    expect(await scoped("model:opus")).toMatchObject({ totalTokens: 400 });
    // A client scope names only the client, so its sum stays as submitted.
    expect(await scoped("client:claude")).toMatchObject({ totalTokens: 500 });

    const allTime = await getLeaderboardData("all", 1, 50, "tokens", "client:lmstudio");
    expect(pick(allTime.users, ids.hider)).toBeUndefined();
  });

  it("applies the same filter to group searches", async () => {
    expect(pick((await getGroupLeaderboardData(groupId, "all", 1, 50, "tokens", "client:lmstudio")).users, ids.hider)).toBeUndefined();
    expect(pick((await getGroupLeaderboardData(groupId, "all")).users, ids.hider)).toMatchObject({ totalTokens: 3800 });

    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("1998-05-06T12:00:00.000Z"));
    try {
      const week = await getGroupLeaderboardData(groupId, "week", 1, 50, "tokens", "model:local-x");
      expect(pick(week.users, ids.hider)).toBeUndefined();
      const unscoped = await getGroupLeaderboardData(groupId, "week");
      expect(pick(unscoped.users, ids.hider)).toMatchObject({ totalTokens: 3800 });
    } finally {
      vi.useRealTimers();
    }
  });

  it("lists only visible entries on the profile, with the rest as one hidden amount", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    vi.setSystemTime(new Date("1998-05-06T12:00:00.000Z"));
    try {
      const result = await loadPublicProfileForPage(ids.hider.username, "all");
      expect(result.kind).toBe("data");
      if (result.kind !== "data") return;
      const { data } = result;
      expect(data.stats).toMatchObject({ totalTokens: 3800, totalCost: 5, inputTokens: 2280, outputTokens: 1520 });
      // `cursor` and `legacy-model` are only known from submission metadata
      // (legacy rows without a breakdown), so they stay listed. `secret-model`
      // only ran under the hidden client, so it does not.
      expect(data.clients).toEqual(["claude", "cursor"]);
      expect(data.models).toEqual(["opus", "legacy-model"]);
      expect(data.modelUsage.map((usage) => usage.model)).toEqual(["opus"]);
      expect(data.hiddenUsage).toEqual({ tokens: 3400, cost: 1 });
      // Days keep their totals; only the named entries go.
      expect(data.contributions.map((day) => [day.date, day.totals.tokens, day.clients.map((c) => c.client)])).toEqual([
        [day1, 1500, ["claude"]],
        [day2, 2300, []],
      ]);
      expect(data.contributions[0].clients[0].models).toEqual({ opus: cell(400, 4) });
    } finally {
      vi.useRealTimers();
    }

    const plain = await loadPublicProfileForPage(ids.plain.username, "all");
    expect(plain.kind === "data" && "hiddenUsage" in plain.data).toBe(false);
  });

  it("keeps hidden cells out of explore facts but not per-user totals", async () => {
    const facts = (await computeFacts(window)).filter((fact) => fact.userId === ids.hider.user);
    expect(facts.map(({ client, model, tokens }) => [client, model, tokens])).toEqual([["claude", "opus", 400]]);

    const totals = (await computeUserTotals(window)).find((row) => row.userId === ids.hider.user);
    expect(totals).toMatchObject({ tokens: 3800, cost: 5 });

    const catalog = await computeCatalogEntries();
    expect(catalog.some((entry) => entry.model === "local-x" || entry.model === "qwen-mlx")).toBe(false);
  });

  it("lists every stored client and model for the owner, hidden or not", async () => {
    const entries = await getSubmittedUsageEntries(ids.hider.user);
    expect(entries.clients.map((entry) => [entry.key, entry.tokens])).toEqual([
      ["lmstudio", 3000],
      ["claude", 500],
      ["kilo", 300],
    ]);
    expect(entries.models.map((entry) => entry.key)).toEqual(["qwen-mlx", "opus", "unknown", "local-x", "secret-model"]);
  });

  it("keeps MCP opt-outs private across submissions and older client/model settings edits", async () => {
    const { user, username, submission } = ids.plain;
    const url = "http://localhost:3000/api/settings/hidden-usage";
    const empty = { clients: [], models: [] };
    const defaults = { hidden: [], hideAll: false };
    const selected = { hidden: ["internal-mcp"], hideAll: false };
    const read = async () => {
      const response = await getSettings(new Request(url));
      expect(response.status).toBe(200);
      return response.json();
    };
    let revision: string;
    const save = async (body: Record<string, unknown>, expectedStatus = 200) => {
      const response = await putSettings(new Request(url, {
        method: "PUT",
        headers: { Origin: "http://localhost:3000", "Content-Type": "application/json" },
        body: JSON.stringify("mcp" in body ? { revision, ...body } : body),
      }));
      expect(response.status).toBe(expectedStatus);
      const result = await response.json();
      if (response.ok) revision = result.revision;
      return result;
    };
    // The submit route replaces this snapshot on the user's single submission row.
    const snapshot = async (names: string[]) => {
      await sql`UPDATE submissions SET mcp_servers = ${sql.json(names)} WHERE id = ${submission}`;
    };
    const rawNames = async () =>
      (await sql`SELECT mcp_servers FROM submissions WHERE id = ${submission}`)[0].mcp_servers;
    const rank = (await getUserRank(username))?.rank;
    expect(rank).toBeGreaterThan(0);
    const expectPublic = async (visible: string[], privateNames: string[] = []) => {
      const page = await loadPublicProfileForPage(username, "all");
      expect(page.kind).toBe("data");
      if (page.kind !== "data") return;
      const response = await getProfile(new Request(`http://localhost:3000/api/users/${username}`), {
        params: Promise.resolve({ username }),
      });
      expect(response.status).toBe(200);
      for (const profile of [page.data, await response.json()]) {
        expect(profile.mcpServers).toEqual(visible);
        expect(profile.stats).toMatchObject({ totalTokens: 450, totalCost: 4.5 });
        expect(profile.user.rank).toBe(rank);
        const payload = JSON.stringify(profile).toLowerCase();
        expect(payload).not.toContain('"hideall"');
        for (const name of privateNames) expect(payload).not.toContain(name.toLowerCase());
      }
    };

    const initial = [" Docs-MCP ", "Internal-MCP", "internal-mcp"];
    await snapshot(initial);
    await expectPublic(["Docs-MCP", "Internal-MCP"]);
    expect((await getSettings(new Request(url))).status).toBe(401);
    sessionCookies.set("tt_session", { value: await createSession(user) });
    const first = await read();
    revision = first.revision;
    expect(first.mcp).toEqual({ ...defaults, names: ["Docs-MCP", "Internal-MCP"] });
    expect(await save({ ...empty, mcp: { hidden: [" INTERNAL-MCP "], hideAll: false } })).toMatchObject({
      success: true, hidden: empty, mcp: selected,
    });
    await expectPublic(["Docs-MCP"], selected.hidden);
    expect(await rawNames()).toEqual(initial);

    // A name can disappear, then return with different casing. A settings client
    // unaware of MCP preferences must not clear that choice in the meantime.
    await snapshot(["New-MCP"]);
    const usage = { clients: ["claude"], models: ["opus"] };
    expect(await save(usage)).toMatchObject({ success: true, hidden: usage, mcp: selected });
    expect(await read()).toMatchObject({ hidden: usage, mcp: { ...selected, names: ["New-MCP"] } });
    await snapshot([" INTERNAL-mcp ", "New-MCP"]);
    await expectPublic(["New-MCP"], selected.hidden);

    const all = { ...selected, hideAll: true };
    const olderTab = revision;
    await save({ ...usage, mcp: all });
    await save({ ...empty, mcp: selected, revision: olderTab }, 409);
    expect(await read()).toMatchObject({ hidden: usage, mcp: all });
    expect(await save(empty)).toMatchObject({ success: true, hidden: empty, mcp: all });
    const latest = ["Future-MCP", "Internal-MCP", "New-MCP"];
    await snapshot(latest);
    await expectPublic([], latest);
    expect((await read()).mcp).toEqual({ ...all, names: latest });
    expect(await rawNames()).toEqual(latest);

    await save({ ...empty, mcp: defaults });
    expect((await read()).mcp).toEqual({ ...defaults, names: latest });
    await expectPublic(latest);
  });
});
