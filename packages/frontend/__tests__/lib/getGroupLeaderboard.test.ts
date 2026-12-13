import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { unstable_cache } from "next/cache";

import { expectNoNarrowedCostCast } from "../support/costCastWidths";

const mockState = vi.hoisted(() => {
  const periodRows: Array<Record<string, unknown>> = [];
  const allTimeRows: Array<Record<string, unknown>> = [];
  const scopedAllTimeRows: Array<Record<string, unknown>> = [];
  const statsRows: Array<Record<string, unknown>> = [];
  const countRows: Array<Record<string, unknown>> = [];
  const fromCalls: unknown[] = [];
  const orderByCalls: unknown[][] = [];

  const tables = {
    users: {
      id: "users.id",
      username: "users.username",
      displayName: "users.displayName",
      avatarUrl: "users.avatarUrl",
      leaderboardHidden: "users.leaderboardHidden",
      hiddenUsage: "users.hiddenUsage",
    },
    submissions: {
      id: "submissions.id",
      userId: "submissions.userId",
      totalTokens: "submissions.totalTokens",
      totalCost: "submissions.totalCost",
    },
    dailyBreakdown: {
      submissionId: "dailyBreakdown.submissionId",
      date: "dailyBreakdown.date",
      tokens: "dailyBreakdown.tokens",
      cost: "dailyBreakdown.cost",
      sourceBreakdown: "dailyBreakdown.sourceBreakdown",
    },
    groupMembers: {
      groupId: "groupMembers.groupId",
      userId: "groupMembers.userId",
      role: "groupMembers.role",
    },
  };

  const eq = vi.fn(() => "eq");
  const desc = vi.fn(() => "desc");
  const asc = vi.fn(() => "asc");
  const and = vi.fn(() => "and");
  const gte = vi.fn(() => "gte");
  const lte = vi.fn(() => "lte");
  const sql = Object.assign(
    vi.fn((strings: TemplateStringsArray, ...values: unknown[]) => ({
      strings: Array.from(strings),
      values,
      as: () => ({}),
    })),
    {
      join: vi.fn((items: unknown[], separator: unknown) => ({
        kind: "join",
        items,
        separator,
      })),
      raw: vi.fn(),
    }
  );

  function nextRows(table: unknown) {
    if (table === tables.dailyBreakdown) {
      return [...periodRows];
    }
    if (table === tables.submissions) {
      return [...allTimeRows];
    }
    if (table === tables.groupMembers) {
      return countRows.shift() ? [...countRows] : [];
    }
    return statsRows.shift() ? [...statsRows] : [];
  }

  const db = {
    execute: vi.fn(() => Promise.resolve([...scopedAllTimeRows])),
    select: vi.fn(() => {
      let selectedTable: unknown;
      const builder = {
        from: vi.fn((table: unknown) => {
          selectedTable = table;
          fromCalls.push(table);
          return builder;
        }),
        innerJoin: vi.fn(() => builder),
        leftJoin: vi.fn(() => builder),
        where: vi.fn(() => builder),
        groupBy: vi.fn(() => builder),
        orderBy: vi.fn((...args: unknown[]) => {
          orderByCalls.push(args);
          return builder;
        }),
        limit: vi.fn(() => builder),
        offset: vi.fn(() => builder),
        then: (resolve: (value: unknown) => unknown) => resolve(nextRows(selectedTable)),
      };

      return builder;
    }),
  };

  return {
    db,
    tables,
    fromCalls,
    orderByCalls,
    eq,
    desc,
    asc,
    and,
    gte,
    lte,
    sql,
    reset() {
      periodRows.length = 0;
      allTimeRows.length = 0;
      scopedAllTimeRows.length = 0;
      statsRows.length = 0;
      countRows.length = 0;
      fromCalls.length = 0;
      orderByCalls.length = 0;
      db.select.mockClear();
      db.execute.mockClear();
      eq.mockClear();
      desc.mockClear();
      asc.mockClear();
      and.mockClear();
      gte.mockClear();
      lte.mockClear();
      sql.mockClear();
      sql.join.mockClear();
      sql.raw.mockClear();
    },
    setPeriodRows(rows: Array<Record<string, unknown>>) {
      periodRows.length = 0;
      periodRows.push(...rows);
    },
    setAllTimeRows(rows: Array<Record<string, unknown>>) {
      allTimeRows.length = 0;
      allTimeRows.push(...rows);
    },
    setScopedAllTimeRows(rows: Array<Record<string, unknown>>) {
      scopedAllTimeRows.length = 0;
      scopedAllTimeRows.push(...rows);
    },
  };
});

vi.mock("next/cache", () => ({
  unstable_cache: vi.fn((fn: () => unknown) => fn),
}));

vi.mock("@/lib/db", () => ({
  db: mockState.db,
  users: mockState.tables.users,
  submissions: mockState.tables.submissions,
  dailyBreakdown: mockState.tables.dailyBreakdown,
  groupMembers: mockState.tables.groupMembers,
}));

vi.mock("drizzle-orm", () => ({
  eq: mockState.eq,
  desc: mockState.desc,
  asc: mockState.asc,
  and: mockState.and,
  gte: mockState.gte,
  lte: mockState.lte,
  sql: mockState.sql,
}));

type ModuleExports = typeof import("../../src/lib/groups/getGroupLeaderboard");

let getGroupLeaderboardData: ModuleExports["getGroupLeaderboardData"];

function selectedKeys(callIndex: number): string[] {
  const calls = mockState.db.select.mock.calls as unknown as Array<
    [Record<string, unknown> | undefined]
  >;
  return Object.keys(calls[callIndex]?.[0] ?? {});
}

function renderSql(value: unknown): string {
  if (Array.isArray(value)) {
    return value.map(renderSql).join("");
  }
  if (!value || typeof value !== "object") {
    return String(value ?? "");
  }

  const join = value as { kind?: string; items?: unknown[]; separator?: unknown };
  if (join.kind === "join") {
    return (join.items ?? []).map(renderSql).join(renderSql(join.separator));
  }

  const query = value as { strings?: string[]; values?: unknown[] };
  if (!query.strings) {
    return String(value);
  }
  return query.strings.reduce(
    (text, part, index) =>
      `${text}${part}${index < (query.values?.length ?? 0) ? renderSql(query.values?.[index]) : ""}`,
    ""
  );
}

function scopedAllTimeQuery(): string {
  const calls = mockState.db.execute.mock.calls as unknown as Array<[unknown]>;
  return renderSql(calls.at(-1)?.[0]);
}

beforeAll(async () => {
  const groupLeaderboardModule = await import("../../src/lib/groups/getGroupLeaderboard");
  getGroupLeaderboardData = groupLeaderboardModule.getGroupLeaderboardData;
});

beforeEach(() => {
  mockState.reset();
  vi.mocked(unstable_cache).mockClear();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("group leaderboard data", () => {
  it("uses a new cache key when the group's local calendar crosses midnight", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-01T07:59:00Z"));
    const before = await getGroupLeaderboardData("group-1", "month", 1, 50, "tokens", "", "America/Los_Angeles");
    const beforeKey = vi.mocked(unstable_cache).mock.calls.at(-1)?.[1];
    vi.setSystemTime(new Date("2026-03-01T08:01:00Z"));
    const after = await getGroupLeaderboardData("group-1", "month", 1, 50, "tokens", "", "America/Los_Angeles");
    const afterKey = vi.mocked(unstable_cache).mock.calls.at(-1)?.[1];
    expect(before.dateRange).toEqual({ start: "2026-02-01", end: "2026-02-28" });
    expect(after.dateRange).toEqual({ start: "2026-03-01", end: "2026-03-01" });
    expect(afterKey).not.toEqual(beforeKey);
  });

  it.each([
    ["month", "2026-02-01", "2026-02-28"],
    ["last-month", "2026-01-01", "2026-01-31"],
    ["week", "2026-02-22", "2026-02-28"],
    ["last-week", "2026-02-15", "2026-02-21"],
  ] as const)("queries and caches %s using the group's local calendar", async (period, start, end) => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-01T00:30:00Z"));
    const leaderboard = await getGroupLeaderboardData("group-1", period, 1, 50, "tokens", "", "America/Los_Angeles", 0);
    expect(mockState.gte).toHaveBeenCalledWith(mockState.tables.dailyBreakdown.date, start);
    expect(mockState.lte).toHaveBeenCalledWith(mockState.tables.dailyBreakdown.date, end);
    expect(leaderboard).toMatchObject({ dateRange: { start, end }, timeZone: "America/Los_Angeles", weekStartsOn: 0 });
    expect(unstable_cache).toHaveBeenCalledWith(expect.any(Function), [
      `group-leaderboard:group-1:${period}:1:50:tokens::America/Los_Angeles:0:${start}:${end}`,
    ], expect.objectContaining({ revalidate: 60 }));
  });

  const rows = [
    {
      userId: "user-alice",
      username: "alice",
      displayName: "Alice",
      avatarUrl: null,
      role: "owner",
      tokens: 200,
      cost: 2,
    },
    {
      userId: "user-bob",
      username: "bob",
      displayName: "Bob",
      avatarUrl: null,
      role: "member",
      tokens: 600,
      cost: 6,
    },
  ];

  it("builds period rankings from daily rows scoped through group membership", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-07T18:45:00Z"));
    mockState.setPeriodRows(rows);

    const leaderboard = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens");

    expect(mockState.fromCalls).toContain(mockState.tables.dailyBreakdown);
    expect(mockState.gte).toHaveBeenCalledWith(
      mockState.tables.dailyBreakdown.date,
      "2026-03-02"
    );
    expect(mockState.lte).toHaveBeenCalledWith(
      mockState.tables.dailyBreakdown.date,
      "2026-03-07"
    );
    expect(mockState.eq).toHaveBeenCalledWith(
      mockState.tables.groupMembers.groupId,
      "group-1"
    );
    expect(leaderboard.users.map((user) => user.username)).toEqual(["bob", "alice"]);
    expect(leaderboard.users[0]).toMatchObject({
      rank: 1,
      role: "member",
      totalTokens: 600,
    });
    expect(leaderboard.stats).toEqual({
      totalTokens: 800,
      totalCost: 8,
      activeUsers: 2,
      totalMembers: 0,
    });
    expect(Object.keys(leaderboard.users[0]).sort()).toEqual([
      "avatarUrl",
      "displayName",
      "rank",
      "role",
      "totalCost",
      "totalTokens",
      "userId",
      "username",
    ]);
    expect(selectedKeys(1)).toEqual([
      "userId",
      "username",
      "displayName",
      "avatarUrl",
      "role",
      "tokens",
      "cost",
      "sourceBreakdown",
      "hiddenUsage",
    ]);
  });

  it("filters search results after computing scoped ranks", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-07T18:45:00Z"));
    mockState.setPeriodRows(rows);

    const leaderboard = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens", "ali");

    expect(leaderboard.users).toHaveLength(1);
    expect(leaderboard.users[0]).toMatchObject({
      rank: 2,
      username: "alice",
    });
    expect(leaderboard.pagination.totalUsers).toBe(1);
  });

  it("finds a period member by display name without changing their rank", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-07T18:45:00Z"));
    mockState.setPeriodRows([
      { ...rows[0], displayName: "Platform Engineer" },
      rows[1],
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "ENGINEER"
    );

    expect(leaderboard.users).toHaveLength(1);
    expect(leaderboard.users[0]).toMatchObject({
      rank: 2,
      username: "alice",
      displayName: "Platform Engineer",
    });
    expect(leaderboard.pagination.totalUsers).toBe(1);
    expect(leaderboard.stats).toMatchObject({ totalTokens: 800, activeUsers: 2 });
  });

  it("adds deterministic SQL tie-breakers before assigning all-time ranks", async () => {
    mockState.setAllTimeRows([
      {
        userId: "user-alice",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        role: "member",
        totalTokens: 100,
        totalCost: "3.0000",
      },
      {
        userId: "user-bob",
        username: "bob",
        displayName: "Bob",
        avatarUrl: null,
        role: "member",
        totalTokens: 100,
        totalCost: "3.0000",
      },
    ]);

    const leaderboard = await getGroupLeaderboardData("group-1", "all", 1, 50, "tokens");

    expect(mockState.fromCalls).toContain(mockState.tables.submissions);
    expect(mockState.orderByCalls[0]).toHaveLength(4);
    expect(mockState.asc).toHaveBeenCalledWith(mockState.tables.users.username);
    expect(mockState.asc).toHaveBeenCalledWith(mockState.tables.users.id);
    expect(leaderboard.users.map((user) => user.username)).toEqual(["alice", "bob"]);
    expect(selectedKeys(1)).toEqual([
      "userId",
      "username",
      "displayName",
      "avatarUrl",
      "role",
      "totalTokens",
      "totalCost",
    ]);
  });

  it("finds an all-time member by display name and handles null display names", async () => {
    mockState.setAllTimeRows([
      {
        userId: "user-bob",
        username: "bob",
        displayName: null,
        avatarUrl: null,
        role: "member",
        totalTokens: 600,
        totalCost: "6.0000",
      },
      {
        userId: "user-alice",
        username: "alice",
        displayName: "Platform Engineer",
        avatarUrl: null,
        role: "owner",
        totalTokens: 200,
        totalCost: "2.0000",
      },
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "all",
      1,
      50,
      "tokens",
      "platform ENGINEER"
    );

    expect(leaderboard.users).toEqual([
      expect.objectContaining({
        rank: 2,
        username: "alice",
        displayName: "Platform Engineer",
      }),
    ]);
    expect(leaderboard.stats).toMatchObject({ totalTokens: 800, activeUsers: 2 });
  });

  // submissions.total_cost is decimal(18,4); narrowing the cast to DECIMAL(12,4)
  // (max 99,999,999.9999) overflows for any row >= $100,000,000 and crashes the
  // all-time group leaderboard exactly like the global leaderboard.
  it("casts total_cost at full column precision for the all-time group leaderboard", async () => {
    mockState.setAllTimeRows([]);

    await getGroupLeaderboardData("group-1", "all", 1, 50, "cost");

    const sqlTexts = mockState.sql.mock.calls.map((call) => {
      const [strings, ...values] = call as [TemplateStringsArray, ...unknown[]];
      return Array.from(strings).reduce((text, part, index) => {
        const nextValue = index < values.length ? String(values[index]) : "";
        return `${text}${part}${nextValue}`;
      }, "");
    });

    expectNoNarrowedCostCast(sqlTexts);
  });

  it("scopes all-time directives through per-client and per-model daily usage", async () => {
    mockState.setScopedAllTimeRows([
      {
        userId: "user-dana",
        username: "dana",
        displayName: "Dana",
        avatarUrl: null,
        role: "member",
        totalTokens: "300",
        totalCost: "3.0000",
      },
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "all",
      1,
      50,
      "tokens",
      "client:codex model:gpt-5"
    );
    const query = scopedAllTimeQuery();

    expect(mockState.db.execute).toHaveBeenCalledTimes(1);
    expect(query).toContain("FROM group_members gm");
    expect(query).toContain("INNER JOIN daily_breakdown d");
    expect(query).toContain("jsonb_each(COALESCE(d.source_breakdown");
    expect(query).toContain("jsonb_each(COALESCE(client.value->'models'");
    expect(query).toContain("LOWER(client.key) LIKE %codex% ESCAPE '!'");
    expect(query).toContain("LOWER(model.key) LIKE %gpt-5% ESCAPE '!'");
    expect(query).toContain("(model.value->>'tokens')::numeric");
    expect(query).toContain("(model.value->>'cost')::numeric");
    expect(query).toContain("gm.group_id = group-1");
    expect(query).toContain("u.leaderboard_hidden = false");
    expect(query).not.toContain("sources_used");
    expect(query).not.toContain("models_used");
    expect(query).not.toContain("SUM(s.total_tokens)");
    expect(leaderboard.users[0]).toMatchObject({
      rank: 1,
      username: "dana",
      totalTokens: 300,
      totalCost: 3,
    });
    expect(leaderboard.stats).toMatchObject({
      totalTokens: 300,
      totalCost: 3,
      activeUsers: 1,
    });
  });

  it("avoids model expansion for a client-only all-time directive", async () => {
    mockState.setScopedAllTimeRows([]);

    await getGroupLeaderboardData(
      "group-1",
      "all",
      1,
      50,
      "cost",
      "client:codex"
    );
    const query = scopedAllTimeQuery();

    expect(query).toContain("(client.value->>'tokens')::numeric");
    expect(query).toContain("(client.value->>'cost')::numeric");
    expect(query).not.toContain("client.value->'models'");
    expect(query).toContain('ORDER BY "totalCost" DESC, "totalTokens" DESC');
  });

  it("ORs repeated all-time directives and treats LIKE metacharacters literally", async () => {
    mockState.setScopedAllTimeRows([]);

    await getGroupLeaderboardData(
      "group-1",
      "all",
      1,
      50,
      "tokens",
      "client:open_code client:claude model:gpt_5 model:opus"
    );
    const query = scopedAllTimeQuery();

    expect(query).toContain("LOWER(client.key) LIKE %open!_code% ESCAPE '!'");
    expect(query).toContain(" OR LOWER(client.key) LIKE %claude% ESCAPE '!'");
    expect(query).toContain("LOWER(model.key) LIKE %gpt!_5% ESCAPE '!'");
    expect(query).toContain(" OR LOWER(model.key) LIKE %opus% ESCAPE '!'");
  });

  it("keeps the unfiltered all-time path on aggregate submissions", async () => {
    mockState.setAllTimeRows([]);

    await getGroupLeaderboardData("group-1", "all", 1, 50, "tokens");

    expect(mockState.fromCalls).toContain(mockState.tables.submissions);
    expect(mockState.db.execute).not.toHaveBeenCalled();
  });
});

describe("group period leaderboard directive scoping", () => {
  // One device, one day, two clients. The row total (1000/10) is the sum of
  // both, which is exactly what a filtered search must not credit.
  const mixedClientDay = {
    userId: "user-dana",
    username: "dana",
    displayName: "Dana",
    avatarUrl: null,
    role: "member",
    tokens: 1000,
    cost: 10,
    sourceBreakdown: {
      codex: {
        tokens: 300,
        cost: 3,
        models: {
          "gpt-5-codex": { tokens: 200, cost: 2 },
          "gpt-5-mini": { tokens: 100, cost: 1 },
        },
      },
      "claude-code": {
        tokens: 700,
        cost: 7,
        models: {
          "claude-opus-4": { tokens: 700, cost: 7 },
        },
      },
    },
  };

  function useWeekOf(rows: Array<Record<string, unknown>>) {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-07T18:45:00Z"));
    mockState.setPeriodRows(rows);
  }

  it("counts only the filtered client's share of a row shared with other clients", async () => {
    useWeekOf([mixedClientDay]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:codex"
    );

    // 300/3, not the row's 1000/10: claude-code ran on the same day and
    // device but was not asked for.
    expect(leaderboard.users[0]).toMatchObject({
      username: "dana",
      role: "member",
      totalTokens: 300,
      totalCost: 3,
    });
    expect(leaderboard.stats).toMatchObject({
      totalTokens: 300,
      totalCost: 3,
      activeUsers: 1,
    });
  });

  it("keeps a member's hidden models in a client search but never ranks a hidden client", async () => {
    const hiddenUsage = { clients: ["claude-code"], models: ["gpt-5-mini"] };
    useWeekOf([{ ...mixedClientDay, hiddenUsage }]);

    // The client is named, its models are not: like the SQL paths, the sum
    // keeps the hidden gpt-5-mini.
    const client = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens", "client:codex");
    expect(client.users[0]).toMatchObject({ totalTokens: 300, totalCost: 3 });

    const model = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens", "model:gpt-5-mini");
    expect(model.users).toEqual([]);
    const hiddenClient = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens", "client:claude");
    expect(hiddenClient.users).toEqual([]);
  });

  it("combines directive scoping with a case-insensitive display-name search", async () => {
    useWeekOf([{ ...mixedClientDay, displayName: "Staff Engineer" }]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:codex ENGINEER"
    );

    expect(leaderboard.users).toEqual([
      expect.objectContaining({
        rank: 1,
        username: "dana",
        displayName: "Staff Engineer",
        totalTokens: 300,
        totalCost: 3,
      }),
    ]);
  });

  it("counts only the filtered model's share, not every client in the row", async () => {
    useWeekOf([mixedClientDay]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "model:claude-opus-4"
    );

    expect(leaderboard.users[0]).toMatchObject({
      username: "dana",
      totalTokens: 700,
      totalCost: 7,
    });
    expect(leaderboard.stats).toMatchObject({ totalTokens: 700, totalCost: 7 });
  });

  it("sums a model directive across every client that ran the model", async () => {
    useWeekOf([
      {
        ...mixedClientDay,
        sourceBreakdown: {
          codex: {
            tokens: 300,
            cost: 3,
            models: { "gpt-5-codex": { tokens: 300, cost: 3 } },
          },
          crush: {
            tokens: 700,
            cost: 7,
            models: { "gpt-5-codex": { tokens: 500, cost: 5 }, "gpt-4o": { tokens: 200, cost: 2 } },
          },
        },
      },
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "model:gpt-5-codex"
    );

    expect(leaderboard.users[0]).toMatchObject({ totalTokens: 800, totalCost: 8 });
  });

  it("reads client:x model:y as an intersection inside one client", async () => {
    useWeekOf([mixedClientDay]);

    // claude-opus-4 exists in the row, but under claude-code, not codex. The
    // union reading would have credited dana all 300 of her Codex tokens for
    // Opus work she never did there.
    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:codex model:claude-opus-4"
    );

    expect(leaderboard.users).toHaveLength(0);
    expect(leaderboard.stats).toMatchObject({
      totalTokens: 0,
      totalCost: 0,
      activeUsers: 0,
    });
  });

  it("keeps client matching on case-insensitive substrings", async () => {
    useWeekOf([mixedClientDay]);

    // `claude` is not a client id — it is a prefix of `claude-code`, and has
    // matched it since the directive shipped.
    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:CLAUDE"
    );

    expect(leaderboard.users[0]).toMatchObject({ totalTokens: 700, totalCost: 7 });
  });

  it("drops rows with no source breakdown when a directive is active", async () => {
    useWeekOf([
      mixedClientDay,
      {
        userId: "user-erin",
        username: "erin",
        displayName: "Erin",
        avatarUrl: null,
        role: "member",
        tokens: 5000,
        cost: 50,
        sourceBreakdown: null,
      },
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:codex"
    );

    expect(leaderboard.users.map((user) => user.username)).toEqual(["dana"]);
    expect(leaderboard.stats.totalTokens).toBe(300);
  });

  it("ranks on the filtered share, so a heavy unrelated client cannot buy a position", async () => {
    useWeekOf([
      mixedClientDay,
      {
        userId: "user-frank",
        username: "frank",
        displayName: "Frank",
        avatarUrl: null,
        role: "owner",
        tokens: 400,
        cost: 4,
        sourceBreakdown: {
          codex: {
            tokens: 400,
            cost: 4,
            models: { "gpt-5-codex": { tokens: 400, cost: 4 } },
          },
        },
      },
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:codex"
    );

    // dana's 1000-token row outweighs frank's 400 only because 700 of it is
    // claude-code. On Codex alone frank is ahead.
    expect(leaderboard.users.map((user) => user.username)).toEqual(["frank", "dana"]);
    expect(leaderboard.users.map((user) => user.totalTokens)).toEqual([400, 300]);
  });

  it("scopes every daily row a member contributes, not just the first", async () => {
    useWeekOf([
      mixedClientDay,
      {
        ...mixedClientDay,
        sourceBreakdown: {
          codex: {
            tokens: 50,
            cost: 0.5,
            models: { "gpt-5-codex": { tokens: 50, cost: 0.5 } },
          },
        },
        tokens: 50,
        cost: 0.5,
      },
    ]);

    const leaderboard = await getGroupLeaderboardData(
      "group-1",
      "week",
      1,
      50,
      "tokens",
      "client:codex"
    );

    // Both of dana's days fold into one entry, each already narrowed to Codex.
    expect(leaderboard.users).toHaveLength(1);
    expect(leaderboard.users[0]).toMatchObject({ totalTokens: 350, totalCost: 3.5 });
  });

  it("leaves the unfiltered path on the row totals", async () => {
    useWeekOf([mixedClientDay]);

    const leaderboard = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens");

    // No directive, so sourceBreakdown is never consulted and the whole row
    // counts, exactly as before.
    expect(leaderboard.users[0]).toMatchObject({
      username: "dana",
      totalTokens: 1000,
      totalCost: 10,
    });
    expect(leaderboard.stats).toMatchObject({
      totalTokens: 1000,
      totalCost: 10,
      activeUsers: 1,
    });
  });

  it("leaves a plain text search on the row totals", async () => {
    useWeekOf([mixedClientDay]);

    const leaderboard = await getGroupLeaderboardData("group-1", "week", 1, 50, "tokens", "dana");

    expect(leaderboard.users[0]).toMatchObject({ totalTokens: 1000, totalCost: 10 });
  });
});
