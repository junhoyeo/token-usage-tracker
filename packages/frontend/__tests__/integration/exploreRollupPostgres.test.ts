import { randomUUID } from "node:crypto";
import { sql } from "drizzle-orm";
import { afterEach, describe, expect, it, vi } from "vitest";
import { advanceExploreCacheRevision, ExploreRevisionChanged, getExploreCacheGeneration, withExploreRevision } from "@/lib/explore/revision";
import { ExploreRefreshUnavailable, previousPeriodSnapshot, refreshSnapshot } from "@/lib/explore/snapshot";
import { db } from "@/lib/db";
import { computeCatalogEntries, computeFacts, computePeriodRollup, computeWindow } from "@/lib/explore/db";

// Opt in only on an isolated, migrated local database.
const url = process.env.DATABASE_URL ? new URL(process.env.DATABASE_URL) : null;
const isolatedLocal = (url?.hostname === "127.0.0.1" && url.port === "5480"
  && url.pathname.startsWith("/tokscale_analytics_revision_"))
  || (process.env.GITHUB_ACTIONS === "true" && url?.hostname === "localhost"
    && url.port === "5432" && url.pathname === "/tokscale_ci");

describe.skipIf(!isolatedLocal)("explore rollups (PostgreSQL)", () => {
  it("groups devices and periods by raw key before applying each account's visibility", async () => {
    await db.transaction(async (tx) => {
      // Shadow the migrated tables so even unbounded scans see only this fixture.
      await tx.execute(sql`CREATE TEMP TABLE users (LIKE public.users INCLUDING ALL) ON COMMIT DROP`);
      await tx.execute(sql`CREATE TEMP TABLE submissions (LIKE public.submissions INCLUDING ALL) ON COMMIT DROP`);
      await tx.execute(sql`CREATE TEMP TABLE daily_breakdown (LIKE public.daily_breakdown INCLUDING ALL) ON COMMIT DROP`);
      const owner = randomUUID();
      const peer = randomUUID();
      const blocked = randomUUID();
      await tx.execute(sql`
        INSERT INTO users (id, github_id, username, leaderboard_hidden, hidden_usage) VALUES
          (${owner}, 1, 'owner', false, '{"clients":["kilo"],"models":["openai/gpt-5.5"]}'),
          (${peer}, 2, 'peer', false, NULL), (${blocked}, 3, 'blocked', true, NULL)
      `);
      await tx.execute(sql`
        INSERT INTO submissions (user_id, total_tokens, total_cost, input_tokens, output_tokens, date_start, date_end, sources_used, models_used)
        SELECT id, 0, 0, 0, 0, '2031-02-28', '2031-03-15', '{}', '{}' FROM users
      `);
      const day = (user: string, date: string, tokens: number, source: unknown) => tx.execute(sql`
        INSERT INTO daily_breakdown (submission_id, submitted_device_id, date, tokens, cost, input_tokens, output_tokens, source_breakdown)
        VALUES ((SELECT id FROM submissions WHERE user_id = ${user}), gen_random_uuid(), ${date}, ${tokens}, 0, ${tokens}, 0,
                ${source === null ? null : JSON.stringify(source)}::jsonb)
      `);
      const cell = { tokens: 20, cost: 0.25, input: 10, output: 4, cacheRead: 3, cacheWrite: 2, reasoning: 1 };
      await day(owner, "2031-02-28", 5, { codex: { tokens: 5, modelId: "gpt-5.5" } });
      await day(owner, "2031-03-01", 40, { codex: { tokens: 30, modelId: "gpt-5.5" }, kilo: { tokens: 10, modelId: "private" } });
      await day(owner, "2031-03-07", 20, { codex: { ...cell, modelId: "gpt-5.5" } });
      // Two devices on the first current day, one using the legacy shape.
      await day(owner, "2031-03-08", 50, {
        codex: { tokens: 35, modelId: "ignored", models: { "gpt-5.5": cell, "openai/gpt-5.5": { tokens: 15 }, zero: { tokens: 0 } } },
        " KiloCode ": { models: { private: { tokens: 10 }, "openai/gpt-5.5": { tokens: 5 } } },
      });
      await day(owner, "2031-03-08", 20, { codex: { ...cell, models: {}, modelId: "gpt-5.5" } });
      await day(owner, "2031-03-10", 10, []);
      await day(owner, "2031-03-11", 10, null);
      await day(owner, "2031-03-14", 10, { codex: { tokens: 10 } });
      await day(peer, "2031-03-14", 20, { codex: { ...cell, modelId: "openai/gpt-5.5" } });
      await day(blocked, "2031-03-14", 700, { codex: { tokens: 700, modelId: "blocked" } });
      await day(owner, "2031-03-15", 3, { codex: { tokens: 3, modelId: "future" } });

      const catalog = await computeCatalogEntries(tx);
      expect(catalog.sort((a, b) => a.model.localeCompare(b.model))).toEqual([
        { client: "codex", model: "future", firstSeen: "2031-03-15", tokens: 3 },
        { client: "codex", model: "gpt-5.5", firstSeen: "2031-02-28", tokens: 95 },
        { client: "codex", model: "openai/gpt-5.5", firstSeen: "2031-03-14", tokens: 20 },
        { client: "codex", model: "unknown", firstSeen: "2031-03-14", tokens: 10 },
      ]);
      const now = new Date("2031-03-13T12:00:00Z");
      const facts = await computeFacts(await computeWindow("7d", now, tx), tx);
      expect(facts).toHaveLength(4);
      expect(facts).toContainEqual({ userId: owner, client: "codex", model: "gpt-5.5", current: true,
        tokens: 40, cost: 0.5, input: 20, output: 8, cacheRead: 6, cacheWrite: 4, reasoning: 2 });
      expect(facts).toContainEqual(expect.objectContaining({ userId: owner, model: "gpt-5.5", current: false, tokens: 50 }));
      expect(facts).toContainEqual(expect.objectContaining({ userId: peer, model: "openai/gpt-5.5", current: true, tokens: 20 }));
      expect(facts).toContainEqual(expect.objectContaining({ userId: owner, model: "unknown", current: true, tokens: 10 }));

      const week = await computePeriodRollup("7d", undefined, now, tx);
      expect(week.coverage).toMatchObject({ accounts: 2, start: "2031-03-08", end: "2031-03-14", modelIdentifiedShare: 90 / 120 });
      expect(week.models).toMatchObject([{ key: "gpt-5.5", tokens: 60, activeUsers: 2, previousActiveUsers: 1 }]);
      expect(week.agents).toMatchObject([{ key: "codex", tokens: 85 }]);
      expect(week.humans).toMatchObject([{ username: "owner", tokens: 100, activeDays: 4 }, { username: "peer", tokens: 20 }]);
      const all = await computePeriodRollup("all", undefined, now, tx);
      expect(all.models).toMatchObject([{ key: "gpt-5.5", tokens: 115, previousActiveUsers: null }]);
    });
  });
});

describe.skipIf(!isolatedLocal)("Explore refresh coordination (PostgreSQL)", () => {
  const version = `integration-${randomUUID()}`;
  afterEach(async () => {
    vi.unstubAllEnvs();
    await db.execute(sql`DELETE FROM explore_snapshots WHERE version = ${version}`);
  });

  it("shares a concurrent cold result beyond the local promise and refreshes after handoff", async () => {
    const revision = await getExploreCacheGeneration();
    let loads = 0;
    const load = () => refreshSnapshot("catalog", version, revision, async (reader) => {
      const n = ++loads;
      const [row] = await reader.execute<{ held: boolean }>(sql`
        SELECT EXISTS (SELECT FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'advisory') AS held
      `);
      expect(row.held).toBe(true);
      return { n };
    });
    const results = await Promise.all(Array.from({ length: 6 }, load));
    expect(results).toEqual(Array(6).fill({ n: 1 }));
    expect(await load()).toEqual({ n: 1 });
    await db.execute(sql`UPDATE explore_snapshots SET refreshed_at = '2000-01-01' WHERE version = ${version}`);
    expect(await load()).toEqual({ n: 2 });
  });

  it("keeps the last matching period available to followers without extending its lifetime", async () => {
    const revision = await getExploreCacheGeneration();
    const previous = () => previousPeriodSnapshot("30d", version, revision);
    await refreshSnapshot("30d", version, revision, async () => "first");
    await db.execute(sql`UPDATE explore_snapshots SET refreshed_at = now() - interval '11 minutes' WHERE version = ${version}`);
    // A second connection holds the slot while a follower arrives.
    await db.transaction(async (tx) => {
      const key = `explore:${version}:${revision}:30d`;
      await tx.execute(sql`SELECT pg_advisory_xact_lock(hashtextextended(${key}, 0))`);
      await expect(refreshSnapshot("30d", version, revision, async () => "follower")).rejects.toBeInstanceOf(ExploreRefreshUnavailable);
      expect(await previous()).toBe("first");
    });
    // A canceled refresh rolls back before recovery reads on another connection.
    await expect(refreshSnapshot("30d", version, revision, async (reader) => {
      await reader.execute(sql`DO $$ BEGIN RAISE EXCEPTION 'scan canceled' USING ERRCODE = '57014'; END $$`);
    })).rejects.toBeInstanceOf(ExploreRefreshUnavailable);
    expect(await previous()).toBe("first");
    expect(await refreshSnapshot("30d", version, revision, async () => "second")).toBe("second");
  });

  it("rejects recovery across slots, versions, age limits, previews and privacy revisions", async () => {
    const revision = await getExploreCacheGeneration();
    const previous = () => previousPeriodSnapshot("30d", version, revision);
    expect(await previous()).toBeNull();
    await refreshSnapshot("30d", version, revision, async () => "first");
    expect(await previousPeriodSnapshot("7d", version, revision)).toBeNull();
    expect(await previousPeriodSnapshot("30d", "another-version", revision)).toBeNull();
    vi.stubEnv("VERCEL_ENV", "preview");
    expect(await previous()).toBeNull();
    vi.unstubAllEnvs();
    await db.execute(sql`UPDATE explore_snapshots SET refreshed_at = now() - interval '21 minutes' WHERE version = ${version}`);
    expect(await previous()).toBeNull();
    await refreshSnapshot("30d", version, revision, async () => "second");
    await db.transaction(advanceExploreCacheRevision);
    await expect(previous()).rejects.toBeInstanceOf(ExploreRevisionChanged);
    expect(await previousPeriodSnapshot("30d", version, await getExploreCacheGeneration())).toBeNull();
  });

  it("purges even expired snapshots on commit, not on a rolled-back deletion", async () => {
    const revision = await getExploreCacheGeneration();
    await refreshSnapshot("30d", version, revision, async () => "personal data");
    await db.execute(sql`UPDATE explore_snapshots SET refreshed_at = '2000-01-01' WHERE version = ${version}`);
    const stored = () => db.execute(sql`SELECT slot FROM explore_snapshots WHERE version = ${version}`);
    await expect(db.transaction(async (tx) => {
      await advanceExploreCacheRevision(tx);
      throw new Error("abort deletion");
    })).rejects.toThrow("abort deletion");
    expect(await stored()).toHaveLength(1);
    await db.transaction(advanceExploreCacheRevision);
    expect(await stored()).toHaveLength(0);
  });

  it("restarts retired followers outside their old keys without rescanning the retired generation", async () => {
    const before = await getExploreCacheGeneration();
    let scans = 0;
    let release!: () => void;
    let entered!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    const started = new Promise<void>((resolve) => { entered = resolve; });
    const load = () => withExploreRevision((revision) => refreshSnapshot("7d", version, revision, async () => {
      scans++;
      if (revision !== before) return "hidden";
      entered();
      await held;
      return "old";
    }));
    const leader = load();
    await started;
    try {
      const followers = Array.from({ length: 3 }, load);
      await db.transaction(advanceExploreCacheRevision);
      expect(await Promise.all(followers)).toEqual(["hidden", "hidden", "hidden"]);
    } finally {
      release();
    }
    expect(await leader).toBe("hidden");
    expect(await load()).toBe("hidden");
    expect(scans).toBe(2);
  });

  it("releases a failed refresh and never publishes a preview payload", async () => {
    const revision = await getExploreCacheGeneration();
    await expect(refreshSnapshot("all", version, revision, async () => {
      throw new Error("scan failed");
    })).rejects.toThrow("scan failed");
    vi.stubEnv("VERCEL_ENV", "preview");
    expect(await refreshSnapshot("all", version, revision, async () => "preview")).toBe("preview");
    vi.unstubAllEnvs();
    expect(await refreshSnapshot("all", version, revision, async () => "retry")).toBe("retry");
  });
});
