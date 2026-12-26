import type { McpVisibility } from "@/lib/hiddenUsage/mcp";
import { getProfileDateRange } from "@/lib/reportingPeriods";
import { WRAPPED_RANGE } from "@/lib/wrapped/stats";
import {
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vitest";

import { createContributionCalendar } from "../../src/components/profile/ProfileContributionGraph";
import { expectNoNarrowedCostCast } from "../support/costCastWidths";

const mockState = vi.hoisted(() => {
  const selectResults: Array<Array<Record<string, unknown>>> = [];
  const executeResults: Array<Array<Record<string, unknown>>> = [];
  const limitCalls: unknown[] = [];

  const tables = {
    users: {
      id: "users.id",
      username: "users.username",
      displayName: "users.displayName",
      avatarUrl: "users.avatarUrl",
      createdAt: "users.createdAt",
      hiddenUsage: "users.hiddenUsage",
    },
    submissions: {
      id: "submissions.id",
      userId: "submissions.userId",
      totalTokens: "submissions.totalTokens",
      totalCost: "submissions.totalCost",
      inputTokens: "submissions.inputTokens",
      outputTokens: "submissions.outputTokens",
      cacheReadTokens: "submissions.cacheReadTokens",
      cacheCreationTokens: "submissions.cacheCreationTokens",
      reasoningTokens: "submissions.reasoningTokens",
      submitCount: "submissions.submitCount",
      dateStart: "submissions.dateStart",
      dateEnd: "submissions.dateEnd",
      sourcesUsed: "submissions.sourcesUsed",
      modelsUsed: "submissions.modelsUsed",
      mcpServers: "submissions.mcpServers",
      updatedAt: "submissions.updatedAt",
      cliVersion: "submissions.cliVersion",
      schemaVersion: "submissions.schemaVersion",
    },
    dailyBreakdown: {
      submissionId: "dailyBreakdown.submissionId",
      date: "dailyBreakdown.date",
      timestampMs: "dailyBreakdown.timestampMs",
      tokens: "dailyBreakdown.tokens",
      cost: "dailyBreakdown.cost",
      inputTokens: "dailyBreakdown.inputTokens",
      outputTokens: "dailyBreakdown.outputTokens",
      sourceBreakdown: "dailyBreakdown.sourceBreakdown",
    },
  };

  const eq = vi.fn(() => "eq");
  const desc = vi.fn(() => "desc");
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
      raw: vi.fn(),
    },
  );

  function nextSelectResult() {
    return selectResults.shift() ?? [];
  }

  const db = {
    select: vi.fn(() => {
      const builder = {
        from: vi.fn(() => builder),
        where: vi.fn(() => builder),
        innerJoin: vi.fn(() => builder),
        orderBy: vi.fn(() => builder),
        limit: vi.fn((value: unknown) => {
          limitCalls.push(value);
          return builder;
        }),
        then: (resolve: (value: unknown) => unknown) =>
          resolve(nextSelectResult()),
      };

      return builder;
    }),
    execute: vi.fn(async () => executeResults.shift() ?? []),
  };

  return {
    db,
    tables,
    eq,
    desc,
    and,
    gte,
    lte,
    sql,
    reset() {
      selectResults.length = 0;
      executeResults.length = 0;
      limitCalls.length = 0;
      db.select.mockClear();
      db.execute.mockClear();
      eq.mockClear();
      desc.mockClear();
      and.mockClear();
      gte.mockClear();
      lte.mockClear();
      sql.mockClear();
      sql.raw.mockClear();
    },
    pushSelectResult(rows: Array<Record<string, unknown>>) {
      selectResults.push(rows);
    },
    pushExecuteResult(rows: Array<Record<string, unknown>>) {
      executeResults.push(rows);
    },
    limitCalls,
  };
});

const unstableCacheMock = vi.hoisted(() =>
  vi.fn<(fn: () => unknown, keyParts: string[]) => () => unknown>((fn) => fn),
);

vi.mock("next/cache", () => ({ unstable_cache: unstableCacheMock }));

vi.mock("@/lib/db", () => ({
  db: mockState.db,
  users: mockState.tables.users,
  submissions: mockState.tables.submissions,
  dailyBreakdown: mockState.tables.dailyBreakdown,
}));

vi.mock("@/lib/db/usernameLookup", () => {
  class AmbiguousUsernameError extends Error {}

  return {
    AmbiguousUsernameError,
    USERNAME_LOOKUP_LIMIT: 2,
    getSingleUsernameMatch: (rows: readonly unknown[], username: string) => {
      if (rows.length > 1) {
        throw new AmbiguousUsernameError(
          `Multiple users match username ${username} case-insensitively`,
        );
      }
      return rows[0] ?? null;
    },
    normalizeUsernameCacheKey: (username: string) => username.toLowerCase(),
    usernameEqualsIgnoreCase: (username: string) =>
      mockState.sql`lower(${mockState.tables.users.username}) = ${username.toLowerCase()}`,
  };
});

vi.mock(
  "@/lib/submissionFreshness",
  async () => import("../../src/lib/submissionFreshness"),
);

vi.mock("drizzle-orm", () => ({
  eq: mockState.eq,
  desc: mockState.desc,
  sql: mockState.sql,
  and: mockState.and,
  gte: mockState.gte,
  lte: mockState.lte,
}));

type ModuleExports = typeof import("../../src/app/api/users/[username]/route");
type DataModuleExports = typeof import("../../src/lib/publicProfileData");

let GET: ModuleExports["GET"];
let loadPublicProfileForPage: DataModuleExports["loadPublicProfileForPage"];

function serializeSqlCalls(): string[] {
  return mockState.sql.mock.calls.map((call) => {
    const [strings, ...values] = call as [TemplateStringsArray, ...unknown[]];
    const textParts = Array.from(strings);

    return textParts.reduce((text, part, index) => {
      const nextValue = index < values.length ? String(values[index]) : "";
      return `${text}${part}${nextValue}`;
    }, "");
  });
}

/** Whitespace-insensitive view of a query, for asserting on a whole clause. */
function collapseSql(text: string | undefined): string {
  return (text ?? "").replace(/\s+/g, " ").trim();
}

beforeAll(async () => {
  const routeModule = await import("../../src/app/api/users/[username]/route");
  const dataModule = await import("../../src/lib/publicProfileData");
  GET = routeModule.GET;
  loadPublicProfileForPage = dataModule.loadPublicProfileForPage;
});

beforeEach(() => {
  mockState.reset();
  unstableCacheMock.mockClear();
  unstableCacheMock.mockImplementation((fn: () => unknown) => fn);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("public profile page cache", () => {
  it("rolls finite-period keys over at UTC midnight", async () => {
    unstableCacheMock.mockImplementation(
      () => async () => ({ kind: "error", status: 599 }),
    );
    vi.useFakeTimers();

    vi.setSystemTime(new Date("2026-01-31T23:59:59.000Z"));
    mockState.pushSelectResult([{ id: "user-alice", username: "alice" }]);
    await loadPublicProfileForPage("alice", "this-month");
    vi.setSystemTime(new Date("2026-02-01T00:00:01.000Z"));
    mockState.pushSelectResult([{ id: "user-alice", username: "alice" }]);
    await loadPublicProfileForPage("alice", "this-month");

    expect(unstableCacheMock).toHaveBeenNthCalledWith(
      1,
      expect.any(Function),
      ["public-profile-page-v2", "user-alice", "alice", "this-month", "2026-01-31", expect.any(String)],
      expect.any(Object),
    );
    expect(unstableCacheMock).toHaveBeenNthCalledWith(
      2,
      expect.any(Function),
      ["public-profile-page-v2", "user-alice", "alice", "this-month", "2026-02-01", expect.any(String)],
      expect.any(Object),
    );
  });
});

describe("public profile page cache (custom range)", () => {
  it("separates cached annual reads across privacy changes", async () => {
    unstableCacheMock.mockImplementation(() => async () => ({}));
    const range = { start: "2026-01-01", end: "2026-12-31" };
    for (const revision of ["23", "24"]) {
      mockState.pushSelectResult([{ id: "user-alice", username: "alice" }]);
      await loadPublicProfileForPage("alice", "custom", range, revision);
      expect(unstableCacheMock).toHaveBeenLastCalledWith(
        expect.any(Function), expect.arrayContaining([range.start, range.end, revision]), expect.any(Object),
      );
    }
  });

  it("keys a custom window by its dates", async () => {
    unstableCacheMock.mockImplementation(
      () => async () => ({ kind: "error", status: 599 }),
    );
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-01-31T12:00:00.000Z"));

    mockState.pushSelectResult([{ id: "user-alice", username: "alice" }]);
    await loadPublicProfileForPage("alice", "custom", {
      start: "2026-01-01",
      end: "2026-01-15",
    });

    expect(unstableCacheMock).toHaveBeenCalledWith(
      expect.any(Function),
      [
        "public-profile-page-v2", "user-alice", "alice", "custom", "2026-01-31",
        expect.any(String), "2026-01-01", "2026-01-15",
      ],
      expect.any(Object),
    );
  });
});

describe("public MCP server visibility", () => {
  const owner = {
    id: "user-alice",
    username: "alice",
    displayName: "Alice",
    avatarUrl: null,
    createdAt: "2026-01-01T00:00:00.000Z",
  };
  const policy = { hidden: ["acme-ci", "retired-tool"], hideAll: false };
  const servers = ["GitHub", "Acme-CI"];

  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-28T12:00:00.000Z"));
  });

  function queueProfile(mcp: McpVisibility | null, mcpServers = servers, latestPolicy = mcp) {
    mockState.pushSelectResult([{
      ...owner,
      hiddenUsage: mcp ? { clients: [], models: [], mcp } : null,
    }]);
    const date = "2026-06-28";
    const usage = { tokens: 150, input: 100, output: 50, cost: 1, messages: 1 };
    mockState.pushSelectResult([{
      totalTokens: usage.tokens, totalCost: usage.cost, inputTokens: usage.input,
      outputTokens: usage.output, submissionCount: 2, earliestDate: date, latestDate: date,
    }]);
    mockState.pushSelectResult([{
      id: "sub-1", sourcesUsed: ["codex"], modelsUsed: ["gpt-5.5"], mcpServers,
      visibility: latestPolicy ? { clients: [], models: [], mcp: latestPolicy } : null,
      updatedAt: new Date("2026-06-28T10:00:00.000Z"), cliVersion: "4.23.1", schemaVersion: 2,
    }]);
    mockState.pushSelectResult([{
      date, tokens: usage.tokens, cost: "1.0000", inputTokens: usage.input, outputTokens: usage.output,
      sourceBreakdown: { codex: { ...usage, models: { "gpt-5.5": usage } } },
    }]);
  }

  it("filters resubmitted names in period JSON without changing rank, totals or breakdowns", async () => {
    const read = async () => {
      mockState.pushExecuteResult([{ rank: 4, ranked_users: 72 }]);
      mockState.pushExecuteResult([{ period_count: 2, earliest_tracked_date: "2026-05-01" }]);
      const response = await GET(new Request("http://localhost:3000/api/users/alice?period=week"), {
        params: Promise.resolve({ username: "alice" }),
      });
      expect(response.status).toBe(200);
      expect(response.headers.get("cache-control")).toContain("no-store");
      return response.json();
    };

    queueProfile(null);
    const original = await read();
    expect(original).toMatchObject({
      user: { rank: 4 }, stats: { totalTokens: 150, totalCost: 1 },
      clients: ["codex"], models: ["gpt-5.5"], mcpServers: servers,
    });

    queueProfile(policy, ["GitHub"]);
    expect(await read()).toEqual({ ...original, mcpServers: ["GitHub"] });

    queueProfile(policy, ["GitHub", " ACME-Ci ", "Retired-Tool", "New-Server"]);
    const filtered = await read();
    expect(filtered).toEqual({ ...original, mcpServers: ["GitHub", "New-Server"] });
    expect(JSON.stringify(filtered)).not.toMatch(/acme-ci|retired-tool|hideAll|"hidden"/i);

    // Hide-all can be committed after the owner lookup, before a new upload.
    queueProfile(null, ["Future-Server"], { ...policy, hideAll: true });
    expect(await read()).toEqual({ ...original, mcpServers: [] });
    queueProfile(policy, ["Acme-CI", "New-Server"], { hidden: ["new-server"], hideAll: false });
    expect(await read()).toEqual({ ...original, mcpServers: [] });
    queueProfile({ ...policy, hideAll: true }, ["GitHub", "Future-Server"]);
    expect(await read()).toEqual({ ...original, mcpServers: [] });
  });

  it.each(["all", "custom"] as const)("isolates cached %s profiles by visibility", async (period) => {
    const cache = new Map<string, unknown>();
    unstableCacheMock.mockImplementation((load, keys) => async () => {
      const key = JSON.stringify(keys);
      if (!cache.has(key)) cache.set(key, await load());
      return cache.get(key);
    });
    const read = () => period === "custom"
      ? loadPublicProfileForPage("alice", period, WRAPPED_RANGE, "23")
      : loadPublicProfileForPage("alice", period);

    queueProfile(null);
    const original = await read();
    expect(original).toMatchObject({ kind: "data", data: { mcpServers: servers } });
    // Untouched accounts still hit cache after the fresh owner lookup.
    mockState.pushSelectResult([{ ...owner, hiddenUsage: null }]);
    expect(await read()).toEqual(original);

    queueProfile(policy);
    const filtered = await read();
    expect(filtered).toMatchObject({ kind: "data", data: { mcpServers: ["GitHub"] } });
    expect(JSON.stringify(filtered)).not.toMatch(/acme-ci|retired-tool|hideAll|"hidden"/i);

    const otherChoice = { ...policy, hidden: ["github", "retired-tool"] };
    queueProfile(otherChoice);
    expect(await read()).toMatchObject({ kind: "data", data: { mcpServers: ["Acme-CI"] } });

    queueProfile({ ...otherChoice, hideAll: true });
    expect(await read()).toMatchObject({ kind: "data", data: { mcpServers: [] } });
    expect(JSON.stringify(unstableCacheMock.mock.calls)).not.toMatch(/acme-ci|retired-tool/i);
  });
});

describe("GET /api/users/[username]", () => {
  it("redirects mixed-case requests to the canonical username path", async () => {
    mockState.pushSelectResult([
      {
        id: "user-imlunahey",
        username: "ImLunaHey",
        displayName: "Luna",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 0,
        totalCost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 0,
        earliestDate: null,
        latestDate: null,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/imlunahey"),
      { params: Promise.resolve({ username: "imlunahey" }) },
    );
    const sqlTexts = serializeSqlCalls();

    expect(response.status).toBe(308);
    expect(response.headers.get("location")).toBe(
      "http://localhost:3000/api/users/ImLunaHey",
    );
    expect(mockState.limitCalls[0]).toBe(2);
    expect(
      sqlTexts.some((text) =>
        text.toLowerCase().includes("lower(users.username) = imlunahey"),
      ),
    ).toBe(true);
  });

  it("returns the profile payload when the request already uses the canonical username", async () => {
    mockState.pushSelectResult([
      {
        id: "user-imlunahey",
        username: "ImLunaHey",
        displayName: "Luna",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 0,
        totalCost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 0,
        earliestDate: null,
        latestDate: null,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/ImLunaHey"),
      { params: Promise.resolve({ username: "ImLunaHey" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.user.username).toBe("ImLunaHey");
  });

  it("casts total_cost at full column precision in the profile stats query", async () => {
    mockState.pushSelectResult([
      {
        id: "user-alice",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 0,
        totalCost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 0,
        earliestDate: null,
        latestDate: null,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([]);

    await GET(new Request("http://localhost:3000/api/users/alice"), {
      params: Promise.resolve({ username: "alice" }),
    });

    // submissions.total_cost is decimal(18,4); a narrower cast overflows for a
    // profile whose lifetime cost has grown past the narrowed ceiling.
    expectNoNarrowedCostCast(serializeSqlCalls());
  });

  it("rejects ambiguous case-insensitive username matches", async () => {
    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "ImLunaHey",
        displayName: "Luna",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
      {
        id: "user-2",
        username: "imlunahey",
        displayName: "Luna Duplicate",
        avatarUrl: null,
        createdAt: "2026-01-02T00:00:00.000Z",
      },
    ]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/imlunahey"),
      { params: Promise.resolve({ username: "imlunahey" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(409);
    expect(body).toEqual({ error: "Username is ambiguous" });
    expect(mockState.limitCalls[0]).toBe(2);
  });

  it("aggregates same-date rows from multiple submitted devices into one profile contribution", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-12T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 37,
        totalCost: 2.25,
        inputTokens: 27,
        outputTokens: 10,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 2,
        earliestDate: "2026-04-30",
        latestDate: "2026-04-30",
        sessionCount: 0,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex"],
        modelsUsed: ["gpt-5.5"],
        updatedAt: new Date("2026-04-30T12:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        date: "2024-06-06",
        timestampMs: 50,
        tokens: 10,
        cost: "1.0000",
        inputTokens: 10,
        outputTokens: 0,
        sourceBreakdown: {
          codex: {
            tokens: 10,
            cost: 1,
            input: 10,
            output: 0,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
            messages: 1,
            models: {
              "gpt-legacy": {
                tokens: 10,
                cost: 1,
                input: 10,
                output: 0,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                messages: 1,
              },
            },
          },
        },
      },
      {
        date: "2026-04-30",
        timestampMs: 100,
        tokens: 12,
        cost: "0.5000",
        inputTokens: 7,
        outputTokens: 5,
      sourceBreakdown: {
        codex: {
          tokens: 12,
            cost: 0.5,
            input: 7,
            output: 5,
            cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 1,
          modelId: "gpt-legacy",
          },
        },
      },
      {
        date: "2026-04-30",
        timestampMs: 200,
        tokens: 15,
        cost: "0.7500",
        inputTokens: 10,
        outputTokens: 5,
        sourceBreakdown: {
          codex: {
            tokens: 15,
            cost: 0.75,
            input: 10,
            output: 5,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
            messages: 1,
            models: {
              "gpt-5.5": {
                tokens: 15,
                cost: 0.75,
                input: 10,
                output: 5,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                messages: 1,
              },
            },
          },
        },
      },
    ]);
    mockState.pushExecuteResult([{ rank: 4 }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(mockState.gte).not.toHaveBeenCalled();
    expect(body.stats.totalTokens).toBe(37);
    expect(body.chartRange).toEqual({
      start: "2025-07-12",
      end: "2026-07-12",
    });
    expect(body.stats.activeDays).toBe(1);
    expect(body.contributions).toHaveLength(2);
    expect(body.contributions.map((day: { date: string }) => day.date)).toEqual(
      ["2024-06-06", "2026-04-30"],
    );
    expect(body.contributions[1]).toEqual(
      expect.objectContaining({
        date: "2026-04-30",
        timestampMs: 100,
        totals: expect.objectContaining({
          tokens: 27,
          cost: 1.25,
        }),
        tokenBreakdown: expect.objectContaining({
          input: 17,
          output: 10,
        }),
      }),
    );
    expect(body.contributions[1].clients[0]).toEqual(
      expect.objectContaining({
        client: "codex",
        cost: 1.25,
        messages: 2,
        tokens: expect.objectContaining({
          input: 17,
          output: 10,
        }),
      }),
    );
    expect(body.contributions[1].clients[0].models).toEqual(
      expect.objectContaining({
        "gpt-5.5": expect.objectContaining({ tokens: 15, cost: 0.75 }),
        "gpt-legacy": expect.objectContaining({ tokens: 12, cost: 0.5 }),
      }),
    );
    expect(body.modelUsage).toEqual([
      expect.objectContaining({
        model: "gpt-5.5",
        tokens: 15,
        cost: 0.75,
        percentage: 60,
      }),
      expect.objectContaining({
        model: "gpt-legacy",
        tokens: 12,
        cost: 0.5,
        percentage: 40,
      }),
    ]);
  });

  it("merges client model breakdowns without mutating the stored daily rows", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-12T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 35,
        totalCost: 2.25,
        inputTokens: 30,
        outputTokens: 5,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 1,
        earliestDate: "2026-04-30",
        latestDate: "2026-05-01",
        sessionCount: 0,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex", "kilo"],
        modelsUsed: ["gpt-5.5", "k-1"],
        updatedAt: new Date("2026-05-01T12:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);

    const model = (
      tokens: number,
      cost: number,
      input: number,
      output: number,
    ) => ({
      tokens,
      cost,
      input,
      output,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 1,
    });
    // Two shapes that both make the aggregator adopt a stored `models` map and
    // then merge a second breakdown into it: same-date rows from two devices,
    // and a single row whose `kilocode` key folds onto `kilo`.
    const dailyRows = [
      {
        date: "2026-04-30",
        timestampMs: 100,
        tokens: 10,
        cost: "1.0000",
        inputTokens: 10,
        outputTokens: 0,
        sourceBreakdown: {
          codex: {
            ...model(10, 1, 10, 0),
            models: { "gpt-5.5": model(10, 1, 10, 0) },
          },
        },
      },
      {
        date: "2026-04-30",
        timestampMs: 200,
        tokens: 15,
        cost: "0.7500",
        inputTokens: 10,
        outputTokens: 5,
        sourceBreakdown: {
          codex: {
            ...model(15, 0.75, 10, 5),
            models: { "gpt-5.5": model(15, 0.75, 10, 5) },
          },
        },
      },
      {
        date: "2026-05-01",
        timestampMs: 300,
        tokens: 10,
        cost: "0.5000",
        inputTokens: 10,
        outputTokens: 0,
        sourceBreakdown: {
          kilocode: {
            ...model(4, 0.2, 4, 0),
            models: { "k-1": model(4, 0.2, 4, 0) },
          },
          kilo: {
            ...model(6, 0.3, 6, 0),
            models: { "k-1": model(6, 0.3, 6, 0) },
          },
        },
      },
    ];
    const storedRows = structuredClone(dailyRows);
    mockState.pushSelectResult(dailyRows);
    mockState.pushExecuteResult([{ rank: 1 }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.contributions[0].clients[0].models).toEqual({
      "gpt-5.5": expect.objectContaining({ tokens: 25, cost: 1.75 }),
    });
    expect(body.contributions[1].clients[0].client).toBe("kilo");
    expect(body.contributions[1].clients[0].models).toEqual({
      "k-1": expect.objectContaining({ tokens: 10, cost: 0.5 }),
    });

    // The rows are query results, not scratch space. Accumulating into one in
    // place leaves the row reporting a merged total it never carried, which is
    // only harmless while nothing reads it twice — an invariant no caller of
    // this loop states or is obliged to keep.
    expect(dailyRows).toEqual(storedRows);
  });

  it("clamps leap-day rolling ranges to the prior year's last valid day", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2024-02-29T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-leap-day",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2024-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 0,
        totalCost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 0,
        earliestDate: null,
        latestDate: null,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.chartRange).toEqual({
      start: "2023-02-28",
      end: "2024-02-29",
    });
  });

  it("ends the lifetime range on the newest submitted date when it is ahead of UTC today", async () => {
    // 2026-07-23T16:00Z is still the 23rd in UTC — and in America/Los_Angeles —
    // but already the 24th in Asia/Seoul. The owner's CLI bucketed that session
    // into their local 2026-07-24 and submitted it. The range is resolved here,
    // on the server, from the data: no viewer's clock is an input, so the day
    // is visible to a Los Angeles reader exactly as it is to a Seoul one.
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-23T16:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-ahead-of-utc",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 35,
        totalCost: 3.5,
        inputTokens: 20,
        outputTokens: 15,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 2,
        earliestDate: "2026-07-22",
        latestDate: "2026-07-24",
        sessionCount: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex"],
        modelsUsed: ["gpt-5.5"],
        updatedAt: new Date("2026-07-23T15:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        date: "2026-07-22",
        timestampMs: 100,
        tokens: 10,
        cost: "1.0000",
        inputTokens: 6,
        outputTokens: 4,
        sourceBreakdown: {
          codex: {
            tokens: 10,
            cost: 1,
            input: 6,
            output: 4,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
            messages: 1,
            models: {
              "gpt-5.5": {
                tokens: 10,
                cost: 1,
                input: 6,
                output: 4,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                messages: 1,
              },
            },
          },
        },
      },
      {
        date: "2026-07-24",
        timestampMs: 200,
        tokens: 25,
        cost: "2.5000",
        inputTokens: 14,
        outputTokens: 11,
        sourceBreakdown: {
          codex: {
            tokens: 25,
            cost: 2.5,
            input: 14,
            output: 11,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
            messages: 2,
            models: {
              "gpt-5.5": {
                tokens: 25,
                cost: 2.5,
                input: 14,
                output: 11,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
                messages: 2,
              },
            },
          },
        },
      },
    ]);
    mockState.pushExecuteResult([{ rank: 1 }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.chartRange).toEqual({
      start: "2025-07-24",
      end: "2026-07-24",
    });
    expect(body.dateRange.end).toBe("2026-07-24");

    // The graph clips the payload's contributions to the payload's chartRange,
    // so building the calendar the way the client does is the check that the
    // newest day actually renders.
    const calendar = createContributionCalendar(
      body.contributions,
      body.chartRange.start,
      body.chartRange.end,
    );
    expect(calendar.endDate).toBe("2026-07-24");
    expect(calendar.cells.find(({ date }) => date === "2026-07-24")).toEqual(
      expect.objectContaining({ inRange: true, tokens: 25 }),
    );

    // ProfileOverview's "Active days (1y)" and the graph's own count sit on the
    // same screen; both must be scoped to the same window.
    expect(body.stats.activeDays).toBe(2);
    expect(calendar.activeDays).toBe(body.stats.activeDays);
  });

  it("falls back to UTC today when the newest submitted date is unusable", async () => {
    // A `date` column cannot hold this, but the anchor now feeds a Date
    // constructor, and a public profile must not 500 on a malformed value.
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-23T16:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-bad-date",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 0,
        totalCost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 0,
        earliestDate: "2026-07-22",
        latestDate: "2026-13-45",
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.chartRange).toEqual({
      start: "2025-07-23",
      end: "2026-07-23",
    });
  });

  it("ends the 7d window on the newest submitted date when it is ahead of UTC today", async () => {
    // Same owner-ahead-of-UTC case as the lifetime range, on the 7d tab. The
    // anchor is not known when the daily query is built, so the query reaches
    // back from UTC today and the window trims the front: seven days ending on
    // 2026-07-24, not seven days ending on 2026-07-23 with the newest day cut.
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-07-23T16:00:00.000Z"));

    const breakdownFor = (
      client: string,
      model: string,
      tokens: number,
      cost: number,
      input: number,
      output: number,
    ) => ({
      [client]: {
        tokens,
        cost,
        input,
        output,
        cacheRead: 0,
        cacheWrite: 0,
        reasoning: 0,
        messages: 1,
        models: {
          [model]: {
            tokens,
            cost,
            input,
            output,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
            messages: 1,
          },
        },
      },
    });

    mockState.pushSelectResult([
      {
        id: "user-ahead-of-utc",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 125,
        totalCost: 13.5,
        inputTokens: 74,
        outputTokens: 51,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 3,
        earliestDate: "2026-07-17",
        latestDate: "2026-07-24",
        sessionCount: 3,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex", "claude"],
        modelsUsed: ["gpt-5.5", "gpt-legacy"],
        updatedAt: new Date("2026-07-23T15:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        // Fetched (the query reaches back from UTC today) but one day before the
        // anchored window starts. Its cost is the largest of the three, so an
        // intensity scale that still saw it would flatten the two days that do
        // render.
        date: "2026-07-17",
        timestampMs: 50,
        tokens: 90,
        cost: "10.0000",
        inputTokens: 54,
        outputTokens: 36,
        sourceBreakdown: breakdownFor("claude", "gpt-legacy", 90, 10, 54, 36),
      },
      {
        date: "2026-07-22",
        timestampMs: 100,
        tokens: 10,
        cost: "1.0000",
        inputTokens: 6,
        outputTokens: 4,
        sourceBreakdown: breakdownFor("codex", "gpt-5.5", 10, 1, 6, 4),
      },
      {
        date: "2026-07-24",
        timestampMs: 200,
        tokens: 25,
        cost: "2.5000",
        inputTokens: 14,
        outputTokens: 11,
        sourceBreakdown: breakdownFor("codex", "gpt-5.5", 25, 2.5, 14, 11),
      },
    ]);
    mockState.pushExecuteResult([{ rank: 1 }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice?period=week"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();
    const sqlTexts = serializeSqlCalls();

    expect(response.status).toBe(200);
    expect(mockState.gte).toHaveBeenCalledWith(
      mockState.tables.dailyBreakdown.date,
      "2026-07-17",
    );
    expect(mockState.lte).not.toHaveBeenCalled();
    expect(body.chartRange).toEqual({
      start: "2026-07-18",
      end: "2026-07-24",
    });
    expect(body.dateRange).toEqual({ start: "2026-07-18", end: "2026-07-24" });
    expect(body.user.rank).toBe(1);
    expect(
      sqlTexts.some(
        (text) =>
          text.includes("FROM daily_breakdown d") &&
          text.includes("ROW_NUMBER() OVER") &&
          text.includes("d.date >= 2026-07-17") &&
          text.includes("d.date <= 2026-07-23"),
      ),
    ).toBe(true);
    // Rank caches share the UTC window even when personal data is ahead.
    expect(unstableCacheMock).toHaveBeenCalledWith(
      expect.any(Function),
      ["profile-period-rank", "user-ahead-of-utc", "2026-07-17", "2026-07-23"],
      {
        revalidate: 60,
        tags: ["leaderboard", "user:alice"],
      },
    );
    expect(body.stats).toEqual(
      expect.objectContaining({
        totalTokens: 35,
        totalCost: 3.5,
        inputTokens: 20,
        outputTokens: 15,
        activeDays: 2,
      }),
    );

    // Everything scoped to the window agrees with it: the payload's days, the
    // intensity scale built from them, and the period-scoped metadata.
    expect(body.contributions.map((day: { date: string }) => day.date)).toEqual(
      ["2026-07-22", "2026-07-24"],
    );
    expect(
      body.contributions.map((day: { intensity: number }) => day.intensity),
    ).toEqual([2, 4]);
    expect(body.clients).toEqual(["codex"]);
    expect(body.models).toEqual(["gpt-5.5"]);

    const calendar = createContributionCalendar(
      body.contributions,
      body.chartRange.start,
      body.chartRange.end,
    );
    expect(calendar.endDate).toBe("2026-07-24");
    expect(calendar.cells.find(({ date }) => date === "2026-07-24")).toEqual(
      expect.objectContaining({ inRange: true, tokens: 25 }),
    );
    expect(calendar.activeDays).toBe(body.stats.activeDays);
  });

  async function assertProfilePeriod({
    period,
    start,
    end,
    latestDate = end,
    now = "2026-06-28T12:00:00.000Z",
    outsideDate,
  }: {
    period: "week" | "month" | "this-month" | "last-month";
    start: string;
    end: string;
    latestDate?: string;
    now?: string;
    outsideDate?: string;
  }) {
    vi.useFakeTimers();
    vi.setSystemTime(new Date(now));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1000,
        totalCost: 10,
        inputTokens: 600,
        outputTokens: 400,
        cacheReadTokens: 100,
        cacheCreationTokens: 50,
        reasoningTokens: 25,
        submissionCount: 3,
        earliestDate: "2026-01-01",
        latestDate,
        sessionCount: 8,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex", "claude"],
        modelsUsed: ["gpt-5.5", "claude-sonnet-4-5"],
        updatedAt: new Date("2026-06-28T10:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        date: period === "last-month" ? "2026-05-22" : "2026-06-22",
        timestampMs: 100,
        tokens: 200,
        cost: "2.0000",
        inputTokens: 120,
        outputTokens: 80,
        sourceBreakdown: {
          codex: {
            tokens: 200,
            cost: 2,
            input: 120,
            output: 80,
            cacheRead: 30,
            cacheWrite: 10,
            reasoning: 5,
            messages: 2,
            models: {
              "gpt-5.5": {
                tokens: 200,
                cost: 2,
                input: 120,
                output: 80,
                cacheRead: 30,
                cacheWrite: 10,
                reasoning: 5,
                messages: 2,
              },
            },
          },
        },
      },
      {
        date: period === "last-month" ? "2026-05-28" : end,
        timestampMs: 200,
        tokens: 300,
        cost: "3.0000",
        inputTokens: 180,
        outputTokens: 120,
        sourceBreakdown: {
          claude: {
            tokens: 300,
            cost: 3,
            input: 180,
            output: 120,
            cacheRead: 40,
            cacheWrite: 20,
            reasoning: 10,
            messages: 3,
            models: {
              "claude-sonnet-4-5": {
                tokens: 300,
                cost: 3,
                input: 180,
                output: 120,
                cacheRead: 40,
                cacheWrite: 20,
                reasoning: 10,
                messages: 3,
              },
            },
          },
        },
      },
      ...(outsideDate ? [{ date: outsideDate, tokens: 999, cost: "9.9900", inputTokens: 999, outputTokens: 0, sourceBreakdown: {} }] : []),
    ]);
    mockState.pushExecuteResult([{ rank: 4 }]);

    const response = await GET(
      new Request(`http://localhost:3000/api/users/alice?period=${period}`),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();
    const sqlTexts = serializeSqlCalls();
    const rankRange = getProfileDateRange(period, new Date(now))!;

    expect(response.status).toBe(200);
    expect(mockState.gte).toHaveBeenCalledWith(
      mockState.tables.dailyBreakdown.date,
      rankRange.start,
    );
    // The final upper bound is resolved from the newest submitted date after fetching.
    expect(mockState.lte).not.toHaveBeenCalled();
    expect(body.period).toBe(period);
    expect(body.dateRange).toEqual({ start, end });
    expect(body.chartRange).toEqual({ start, end });
    expect(body.user.rank).toBe(4);
    expect(
      sqlTexts.some(
        (text) =>
          text.includes("FROM daily_breakdown d") &&
          text.includes("ROW_NUMBER() OVER") &&
          text.includes(`d.date >= ${rankRange.start}`) &&
          text.includes(`d.date <= ${rankRange.end}`),
      ),
    ).toBe(true);
    expect(unstableCacheMock).toHaveBeenCalledWith(
      expect.any(Function),
      ["profile-period-rank", "user-1", rankRange.start, rankRange.end],
      {
        revalidate: 60,
        tags: ["leaderboard", "user:alice"],
      },
    );
    expect(body.stats).toEqual(
      expect.objectContaining({
        totalTokens: 500,
        totalCost: 5,
        inputTokens: 300,
        outputTokens: 200,
        cacheReadTokens: 70,
        cacheWriteTokens: 30,
        reasoningTokens: 15,
        activeDays: 2,
        sessionCount: 0,
      }),
    );
    expect(body.clients).toEqual(["codex", "claude"]);
    expect(body.models).toEqual(["gpt-5.5", "claude-sonnet-4-5"]);
    expect(body.contributions.map((day: { date: string }) => day.date)).toEqual([
      period === "last-month" ? "2026-05-22" : "2026-06-22",
      period === "last-month" ? "2026-05-28" : end,
    ]);
  }

  it.each([
    { period: "week", start: "2026-06-22", end: "2026-06-28" },
    { period: "month", start: "2026-05-30", end: "2026-06-28" },
    { period: "this-month", start: "2026-06-01", end: "2026-06-29" },
    { period: "this-month", start: "2026-06-01", end: "2026-06-30", now: "2026-06-30T12:00:00Z", latestDate: "2026-07-01", outsideDate: "2026-07-01" },
    { period: "last-month", start: "2026-05-01", end: "2026-05-31", latestDate: "2026-06-29" },
  ] as const)(
    "recalculates profile stats, rank and charts for $period ending on $end",
    assertProfilePeriod,
  );

  it("ranks the profile period window the way the leaderboard's period tab does", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-28T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 300,
        totalCost: 3,
        inputTokens: 180,
        outputTokens: 120,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 1,
        earliestDate: "2026-06-28",
        latestDate: "2026-06-28",
        sessionCount: 1,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([
      {
        date: "2026-06-28",
        timestampMs: 100,
        tokens: 300,
        cost: "3.0000",
        inputTokens: 180,
        outputTokens: 120,
        sourceBreakdown: null,
      },
    ]);
    // postgres-js hands a bigint rank back as a string.
    mockState.pushExecuteResult([{ rank: "2" }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice?period=week"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();
    const sqlTexts = serializeSqlCalls();
    const periodRankSql = sqlTexts.find((text) =>
      text.includes("ROW_NUMBER() OVER"),
    );

    expect(response.status).toBe(200);
    expect(body.user.rank).toBe(2);
    // Two users on the same token total have to read the same two distinct
    // positions here and on the leaderboard's period tab, so the window clause
    // has to match it term for term.
    expect(periodRankSql).toBeDefined();
    expect(collapseSql(periodRankSql)).toContain(
      "COUNT(*) OVER () as ranked_users FROM user_totals ) SELECT rank, ranked_users FROM ranked WHERE user_id",
    );
    expect(collapseSql(periodRankSql)).toContain(
      "ROW_NUMBER() OVER (ORDER BY total_tokens DESC, total_cost DESC, LOWER(username) ASC, user_id ASC) as rank",
    );
    // Shared RANK is what this window used to emit, and it is what made a tie
    // read one number on the profile and another on the leaderboard.
    expect(sqlTexts.some((text) => text.includes("RANK() OVER"))).toBe(false);
    // Only the ordering within a tie changed: the same rows are ranked.
    expect(collapseSql(periodRankSql)).toContain(
      "WHERE u.leaderboard_hidden = false AND d.date >= 2026-06-22 AND d.date <= 2026-06-28",
    );
    expect(collapseSql(periodRankSql)).toContain(
      "GROUP BY s.user_id, u.username",
    );
    expect(unstableCacheMock).toHaveBeenCalledWith(
      expect.any(Function),
      ["profile-period-rank", "user-1", "2026-06-22", "2026-06-28"],
      {
        revalidate: 60,
        tags: ["leaderboard", "user:alice"],
      },
    );
  });

  it("keeps the lifetime profile rank on shared RANK", async () => {
    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1000,
        totalCost: 10,
        inputTokens: 600,
        outputTokens: 400,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 1,
        earliestDate: "2026-01-01",
        latestDate: "2026-06-28",
        sessionCount: 1,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([{ rank: "3" }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();
    const sqlTexts = serializeSqlCalls();

    expect(response.status).toBe(200);
    expect(body.user.rank).toBe(3);
    // The leaderboard's all-time tab shares one position between tied users.
    // Ranking this window sequentially would be the same divergence mirrored.
    expect(
      sqlTexts.some((text) =>
        collapseSql(text).includes(
          "RANK() OVER (ORDER BY total_tokens DESC) as rank",
        ),
      ),
    ).toBe(true);
    expect(sqlTexts.some((text) => text.includes("ROW_NUMBER"))).toBe(false);
  });

  it("skips the period rank scan when the user has no daily rows in the window", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-28T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1000,
        totalCost: 10,
        inputTokens: 600,
        outputTokens: 400,
        cacheReadTokens: 100,
        cacheCreationTokens: 50,
        reasoningTokens: 25,
        submissionCount: 3,
        earliestDate: "2026-01-01",
        latestDate: "2026-01-15",
        sessionCount: 8,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex"],
        modelsUsed: ["gpt-5.5"],
        updatedAt: new Date("2026-01-15T10:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);
    // The daily query only reaches back seven days, and this user's rows all
    // predate the window.
    mockState.pushSelectResult([]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice?period=week"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    // A user with no rows in the window has no row in the ranked CTE either,
    // so the answer is known without scanning every user's daily rows.
    expect(body.user.rank).toBeNull();
    expect(body.user.rankedUsers).toBeNull();
    expect(mockState.db.execute).not.toHaveBeenCalled();
    expect(unstableCacheMock).not.toHaveBeenCalled();
  });

  it("keeps a custom range when redirecting to the canonical username", async () => {
    mockState.pushSelectResult([
      {
        id: "user-imlunahey",
        username: "ImLunaHey",
        displayName: "Luna",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);

    const response = await GET(
      new Request(
        "http://localhost:3000/api/users/imlunahey?period=custom&from=2026-06-10&to=2026-06-12",
      ),
      { params: Promise.resolve({ username: "imlunahey" }) },
    );

    expect(response.status).toBe(308);
    expect(response.headers.get("location")).toBe(
      "http://localhost:3000/api/users/ImLunaHey?period=custom&from=2026-06-10&to=2026-06-12",
    );
  });

  it("accepts a custom range of exactly 370 days", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-01T12:00:00.000Z"));
    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2025-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([{ totalTokens: 1000, totalCost: 10 }]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([{ rank: 2 }]);

    const response = await GET(
      new Request(
        "http://localhost:3000/api/users/alice?period=custom&from=2025-11-27&to=2026-12-01",
      ),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();
    const range = { start: "2025-11-27", end: "2026-12-01" };

    expect(response.status).toBe(200);
    expect(body.period).toBe("custom");
    expect(body.dateRange).toEqual(range);
    expect(body.user.rankDateRange).toEqual(range);
  });

  it("scopes rows, totals and rank to a custom range's own dates", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-28T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1000,
        totalCost: 10,
        submissionCount: 3,
        earliestDate: "2026-01-01",
        latestDate: "2026-06-28",
        sessionCount: 8,
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["codex"],
        modelsUsed: ["gpt-5.5"],
        updatedAt: new Date("2026-06-28T10:00:00.000Z"),
        cliVersion: "2.0.0",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      { date: "2026-06-10", tokens: 200, cost: "2.0000", inputTokens: 120, outputTokens: 80, sourceBreakdown: {} },
      { date: "2026-06-12", tokens: 300, cost: "3.0000", inputTokens: 180, outputTokens: 120, sourceBreakdown: {} },
    ]);
    mockState.pushExecuteResult([{ rank: "7", ranked_users: "350" }]);

    const response = await GET(
      new Request(
        "http://localhost:3000/api/users/alice?period=custom&from=2026-06-10&to=2026-06-12",
      ),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();
    const range = { start: "2026-06-10", end: "2026-06-12" };

    expect(response.status).toBe(200);
    expect(mockState.gte).toHaveBeenCalledWith(mockState.tables.dailyBreakdown.date, range.start);
    expect(mockState.lte).toHaveBeenCalledWith(mockState.tables.dailyBreakdown.date, range.end);
    expect(body.period).toBe("custom");
    expect(body.dateRange).toEqual(range);
    expect(body.chartRange).toEqual(range);
    expect(body.user).toMatchObject({ rank: 7, rankedUsers: 350, rankDateRange: range });
    expect(mockState.db.execute).toHaveBeenCalledTimes(1);
    expect(body.stats).toEqual(
      expect.objectContaining({ totalTokens: 500, totalCost: 5, activeDays: 2, sessionCount: 0 }),
    );
    expect(
      serializeSqlCalls().some(
        (text) =>
          text.includes(`d.date >= ${range.start}`) &&
          text.includes(`d.date <= ${range.end}`),
      ),
    ).toBe(true);
    expect(unstableCacheMock).toHaveBeenCalledWith(
      expect.any(Function),
      ["profile-period-rank", "user-1", range.start, range.end],
      expect.any(Object),
    );
  });

  it.each([
    ["a reversed range", "from=2026-06-12&to=2026-06-10"],
    ["a missing end date", "from=2026-06-10"],
    ["an impossible date", "from=2026-02-30&to=2026-03-01"],
    ["a range of 371 days", "from=2025-11-26&to=2026-12-01"],
  ])("falls back to the lifetime profile for %s", async (_label, query) => {
    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([{ totalTokens: 1000, totalCost: 10 }]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([{ rank: 2 }]);

    const response = await GET(
      new Request(`http://localhost:3000/api/users/alice?period=custom&${query}`),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.period).toBe("all");
    expect(body.user.rankDateRange).toBeNull();
    expect(mockState.gte).not.toHaveBeenCalled();
    expect(mockState.lte).not.toHaveBeenCalled();
  });

  it("returns submission freshness metadata for the latest submission", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-03-11T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1200,
        totalCost: 12.5,
        inputTokens: 700,
        outputTokens: 500,
        cacheReadTokens: 100,
        cacheCreationTokens: 50,
        reasoningTokens: 25,
        submissionCount: 2,
        earliestDate: "2026-01-01",
        latestDate: "2026-03-10",
      },
    ]);
    mockState.pushSelectResult([
      {
        sourcesUsed: ["cursor"],
        modelsUsed: ["claude-3-7-sonnet"],
        updatedAt: new Date("2026-01-10T10:00:00.000Z"),
        cliVersion: "1.4.2",
        schemaVersion: 1,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([{ rank: 3 }]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.submissionFreshness).toEqual({
      lastUpdated: "2026-01-10T10:00:00.000Z",
      cliVersion: "1.4.2",
      schemaVersion: 1,
      isStale: true,
    });
    expect(body.updatedAt).toBe("2026-01-10T10:00:00.000Z");
    expect(body.clients).toEqual(["cursor"]);
    expect(body.models).toEqual(["claude-3-7-sonnet"]);
  });

  it("returns null freshness metadata when the user has no submission yet", async () => {
    mockState.pushSelectResult([
      {
        id: "user-2",
        username: "new-user",
        displayName: null,
        avatarUrl: null,
        createdAt: "2026-03-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 0,
        totalCost: 0,
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 0,
        earliestDate: null,
        latestDate: null,
      },
    ]);
    mockState.pushSelectResult([]);
    mockState.pushSelectResult([]);
    mockState.pushExecuteResult([]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/new-user"),
      { params: Promise.resolve({ username: "new-user" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.submissionFreshness).toBeNull();
    expect(body.updatedAt).toBeNull();
    expect(body.clients).toEqual([]);
    expect(body.models).toEqual([]);
  });

  it("includes tracked periodSubmissionCount for finite periods when submission id is present", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-28T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1000,
        totalCost: 10,
        inputTokens: 600,
        outputTokens: 400,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 918,
        earliestDate: "2026-01-01",
        latestDate: "2026-06-28",
        sessionCount: 8,
      },
    ]);
    mockState.pushSelectResult([
      {
        id: "sub-1",
        sourcesUsed: ["codex"],
        modelsUsed: ["gpt-5.5"],
        updatedAt: new Date("2026-06-28T10:00:00.000Z"),
        cliVersion: "4.23.1",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        date: "2026-05-15",
        timestampMs: 100,
        tokens: 200,
        cost: "2.0000",
        inputTokens: 120,
        outputTokens: 80,
        sourceBreakdown: {},
      },
    ]);
    mockState.pushExecuteResult([{ rank: 7 }]);
    mockState.pushExecuteResult([
      { period_count: 19, earliest_tracked_date: "2026-04-20" },
    ]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice?period=last-month"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.stats.submissionCount).toBe(918);
    expect(body.stats.periodSubmissionCount).toBe(19);
    expect(body.stats.submissionTrackingStartDate).toBe("2026-04-20");
  });

  it("omits periodSubmissionCount when daily tracking began inside the period", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-28T12:00:00.000Z"));

    mockState.pushSelectResult([
      {
        id: "user-1",
        username: "alice",
        displayName: "Alice",
        avatarUrl: null,
        createdAt: "2026-01-01T00:00:00.000Z",
      },
    ]);
    mockState.pushSelectResult([
      {
        totalTokens: 1000,
        totalCost: 10,
        inputTokens: 600,
        outputTokens: 400,
        cacheReadTokens: 0,
        cacheCreationTokens: 0,
        reasoningTokens: 0,
        submissionCount: 918,
        earliestDate: "2026-01-01",
        latestDate: "2026-06-28",
        sessionCount: 8,
      },
    ]);
    mockState.pushSelectResult([
      {
        id: "sub-1",
        sourcesUsed: ["codex"],
        modelsUsed: ["gpt-5.5"],
        updatedAt: new Date("2026-06-28T10:00:00.000Z"),
        cliVersion: "4.23.1",
        schemaVersion: 2,
      },
    ]);
    mockState.pushSelectResult([
      {
        date: "2026-05-15",
        timestampMs: 100,
        tokens: 200,
        cost: "2.0000",
        inputTokens: 120,
        outputTokens: 80,
        sourceBreakdown: {},
      },
    ]);
    mockState.pushExecuteResult([{ rank: 7 }]);
    mockState.pushExecuteResult([
      { period_count: 1, earliest_tracked_date: "2026-05-27" },
    ]);

    const response = await GET(
      new Request("http://localhost:3000/api/users/alice?period=last-month"),
      { params: Promise.resolve({ username: "alice" }) },
    );
    const body = await response.json();

    expect(response.status).toBe(200);
    expect(body.stats.submissionCount).toBe(918);
    expect(body.stats.periodSubmissionCount).toBeNull();
    expect(body.stats.submissionTrackingStartDate).toBe("2026-05-27");
  });
});
