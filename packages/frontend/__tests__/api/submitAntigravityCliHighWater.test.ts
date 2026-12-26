import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import { SUPPORTED_VERSIONED_PARSERS } from "../../src/lib/db/parserHighWater";
import { ANTIGRAVITY_FAMILY } from "../../src/lib/db/antigravityTransition";
import type { ClientBreakdownData } from "../../src/lib/db/helpers";

// End-to-end regression for the Antigravity CLI re-attribution.
//
// The CLI used to date every turn of a conversation at the session start, and
// now dates each turn by the timestamp of the generation that produced it. A
// user who submitted under the old dating and rescans after upgrading sends
// the SAME lifetime usage spread across the days it actually ran.
//
// The per-day merge guard defends each stored (day, client) cell against a
// decrease, so on its own it pins the session-start day at its full total and
// inserts the later days on top: the stored lifetime total gains exactly what
// moved, permanently. Registering `antigravity-cli` in
// SUPPORTED_VERSIONED_PARSERS bounds each submission by the device/client
// lifetime high-water instead, so a pure re-attribution credits nothing.
//
// This is a route harness in the style of submitTimezoneResplitRepro: it runs
// the real merge/high-water code against a stateful transaction double that
// records the route's daily_breakdown writes, replays them into an in-memory
// table, and derives the later aggregate read from that table. The device row
// round-trips `parser_versions`/`parser_states` between the two POSTs, which
// is what lets the second submit see the first submit's high-water.
const mockState = vi.hoisted(() => {
  const authenticatePersonalToken = vi.fn();
  const validateSubmission = vi.fn();
  const generateSubmissionHash = vi.fn(() => "submission-hash");
  const revalidateTag = vi.fn();
  const revalidateUsernamePaths = vi.fn();
  const revalidateUserGroupLeaderboards = vi.fn();
  const db = { transaction: vi.fn() };
  return {
    authenticatePersonalToken,
    validateSubmission,
    generateSubmissionHash,
    revalidateTag,
    revalidateUsernamePaths,
    revalidateUserGroupLeaderboards,
    db,
    reset() {
      authenticatePersonalToken.mockReset();
      validateSubmission.mockReset();
      generateSubmissionHash.mockClear();
      revalidateTag.mockClear();
      revalidateUsernamePaths.mockReset();
      revalidateUserGroupLeaderboards.mockReset();
      db.transaction.mockReset();
    },
  };
});

vi.mock("next/cache", () => ({ revalidateTag: mockState.revalidateTag }));

vi.mock("@/lib/auth/personalTokens", () => ({
  authenticatePersonalToken: mockState.authenticatePersonalToken,
}));

vi.mock("@/lib/db", () => ({
  db: mockState.db,
  apiTokens: { id: "apiTokens.id" },
  submissions: {
    id: "submissions.id",
    userId: "submissions.userId",
    totalTokens: "submissions.totalTokens",
    totalCost: "submissions.totalCost",
    inputTokens: "submissions.inputTokens",
    outputTokens: "submissions.outputTokens",
    cacheCreationTokens: "submissions.cacheCreationTokens",
    cacheReadTokens: "submissions.cacheReadTokens",
    reasoningTokens: "submissions.reasoningTokens",
    dateStart: "submissions.dateStart",
    dateEnd: "submissions.dateEnd",
    sourcesUsed: "submissions.sourcesUsed",
    modelsUsed: "submissions.modelsUsed",
    cliVersion: "submissions.cliVersion",
    submissionHash: "submissions.submissionHash",
    schemaVersion: "submissions.schemaVersion",
    hasBackfill: "submissions.hasBackfill",
    totalActiveTimeMs: "submissions.totalActiveTimeMs",
    longestContinuousMs: "submissions.longestContinuousMs",
    maxConcurrentSessions: "submissions.maxConcurrentSessions",
    sessionCount: "submissions.sessionCount",
  },
  submittedDevices: {
    id: "submittedDevices.id",
    userId: "submittedDevices.userId",
    deviceKey: "submittedDevices.deviceKey",
    displayName: "submittedDevices.displayName",
    lastSubmittedAt: "submittedDevices.lastSubmittedAt",
    updatedAt: "submittedDevices.updatedAt",
    parserVersions: "submittedDevices.parserVersions",
    parserStates: "submittedDevices.parserStates",
  },
  dailyBreakdown: {
    id: "dailyBreakdown.id",
    submissionId: "dailyBreakdown.submissionId",
    submittedDeviceId: "dailyBreakdown.submittedDeviceId",
    date: "dailyBreakdown.date",
    timestampMs: "dailyBreakdown.timestampMs",
    activeTimeMs: "dailyBreakdown.activeTimeMs",
    sourceBreakdown: "dailyBreakdown.sourceBreakdown",
    tokens: "dailyBreakdown.tokens",
    cost: "dailyBreakdown.cost",
    inputTokens: "dailyBreakdown.inputTokens",
    outputTokens: "dailyBreakdown.outputTokens",
  },
  users: {
    id: "users.id",
    leaderboardHidden: "users.leaderboardHidden",
    updatedAt: "users.updatedAt",
  },
  moderationActions: {
    id: "moderationActions.id",
    targetUserId: "moderationActions.targetUserId",
    targetUsername: "moderationActions.targetUsername",
    actorUserId: "moderationActions.actorUserId",
    actorUsername: "moderationActions.actorUsername",
    action: "moderationActions.action",
    reason: "moderationActions.reason",
    createdAt: "moderationActions.createdAt",
  },
}));

vi.mock("@/lib/validation/submission", () => ({
  validateSubmission: mockState.validateSubmission,
  generateSubmissionHash: mockState.generateSubmissionHash,
}));

vi.mock("@/lib/db/usernameLookup", () => ({
  normalizeUsernameCacheKey: (username: string) => username.toLowerCase(),
  revalidateUsernamePaths: mockState.revalidateUsernamePaths,
}));

vi.mock("@/lib/groups/cache", () => ({
  revalidateUserGroupLeaderboards: mockState.revalidateUserGroupLeaderboards,
}));

type ModuleExports = typeof import("../../src/app/api/submit/route");
let POST: ModuleExports["POST"];

beforeAll(async () => {
  const routeModule = await import("../../src/app/api/submit/route");
  POST = routeModule.POST;
});

beforeEach(() => {
  mockState.reset();
});

/** Recursively collect every string reachable from a value, in bind order. */
function collectStrings(
  node: unknown,
  out: string[],
  seen = new Set<object>(),
): void {
  if (typeof node === "string") {
    out.push(node);
    return;
  }
  if (!node || typeof node !== "object") return;
  if (seen.has(node as object)) return;
  seen.add(node as object);
  if (Array.isArray(node)) {
    for (const item of node) collectStrings(item, out, seen);
    return;
  }
  for (const value of Object.values(node as Record<string, unknown>)) {
    collectStrings(value, out, seen);
  }
}

type StoredBreakdown = Record<string, ClientBreakdownData>;

type PersistedDay = {
  id: string;
  date: string;
  timestampMs: number | null;
  activeTimeMs: number | null;
  sourceBreakdown: StoredBreakdown;
};

type DeviceRow = {
  id: string;
  parserVersions: Record<string, number>;
  parserStates: Record<string, unknown>;
};

type Store = {
  days: PersistedDay[];
  device: DeviceRow;
  inserted: number;
};

function newStore(): Store {
  return {
    days: [],
    device: { id: "submitted-device-1", parserVersions: {}, parserStates: {} },
    inserted: 0,
  };
}

function storedTokens(store: Store): number {
  return store.days.reduce(
    (total, day) =>
      total +
      Object.values(day.sourceBreakdown).reduce(
        (sum, client) => sum + client.tokens,
        0,
      ),
    0,
  );
}

function storedCost(store: Store): number {
  return store.days.reduce(
    (total, day) =>
      total +
      Object.values(day.sourceBreakdown).reduce(
        (sum, client) => sum + (client.cost ?? 0),
        0,
      ),
    0,
  );
}

function aggregatesRow(store: Store) {
  const totalTokens = storedTokens(store);
  const dates = store.days
    .filter((day) =>
      Object.values(day.sourceBreakdown).some((client) => client.tokens > 0),
    )
    .map((day) => day.date)
    .sort();
  return {
    totalTokens,
    totalCost: storedCost(store).toFixed(4),
    inputTokens: totalTokens,
    outputTokens: 0,
    dateStart: dates[0] ?? null,
    dateEnd: dates[dates.length - 1] ?? null,
    activeDays: dates.length,
    rowCount: store.days.length,
    totalActiveTimeMs: 0,
  };
}

function existingSubmissionRow() {
  return [
    {
      id: "submission-existing",
      totalActiveTimeMs: null,
      longestContinuousMs: null,
      maxConcurrentSessions: null,
      sessionCount: null,
    },
  ];
}

/**
 * Dispatch on the requested column shape rather than on call order: the route
 * re-reads the device's days after the legacy-adoption UPDATE, so the number
 * of SELECTs differs between a first and a later submit.
 */
function selectResult(columns: Record<string, unknown>, store: Store) {
  const keys = new Set(Object.keys(columns));
  if (keys.has("date") && keys.has("sourceBreakdown")) return store.days;
  if (keys.size === 1 && keys.has("sourceBreakdown")) {
    return store.days.map(({ sourceBreakdown }) => ({ sourceBreakdown }));
  }
  if (keys.has("totalTokens")) return [aggregatesRow(store)];
  if (keys.has("id") && keys.has("sessionCount")) return existingSubmissionRow();
  if (keys.has("sessionCount") && keys.has("totalActiveTimeMs")) return [{}];
  if (keys.has("leaderboardHidden")) return [{ leaderboardHidden: false }];
  if (keys.has("action") && keys.has("actorUsername")) return [];
  throw new Error(`unexpected SELECT shape: ${[...keys].join(",")}`);
}

function makeAwaitableBuilder(result: unknown) {
  const builder = {
    from: vi.fn(() => builder),
    where: vi.fn(() => builder),
    for: vi.fn(() => builder),
    limit: vi.fn(() => builder),
    orderBy: vi.fn(() => builder),
    then: (resolve: (value: unknown) => unknown) =>
      Promise.resolve(resolve(result)),
  };
  return builder;
}

function isDailyBreakdownInsert(text: string): boolean {
  // Must not match `INSERT INTO daily_breakdown_reported`.
  return /INSERT INTO daily_breakdown\b(?!_)/.test(text);
}

function installTx(store: Store) {
  const executedSqlArgs: unknown[] = [];
  const selectedColumns: Array<Record<string, unknown>> = [];

  function applyDailyBreakdownWrite(sqlArg: unknown): void {
    const strings: string[] = [];
    collectStrings(sqlArg, strings);
    const text = strings.join("\n");
    if (text.includes("DELETE FROM daily_breakdown")) {
      store.days = store.days.filter((day) => !strings.includes(day.id));
      return;
    }
    const insert = isDailyBreakdownInsert(text);
    // The batch row update; NOT the legacy-adoption `UPDATE ... AS db`, which
    // only re-stamps submitted_device_id and binds no breakdown JSON.
    const update = text.includes("UPDATE daily_breakdown AS d SET");
    if (!insert && !update) return;

    // A chunked statement carries many rows. Within a row clause the date
    // (INSERT) or the row id (UPDATE) is bound before that row's breakdown
    // JSON, so the most recent one seen owns the JSON that follows.
    let date: string | null = null;
    let rowId: string | null = null;
    for (const value of strings) {
      if (/^\d{4}-\d{2}-\d{2}$/.test(value)) {
        date = value;
        continue;
      }
      if (store.days.some((day) => day.id === value)) {
        rowId = value;
        continue;
      }
      if (!value.startsWith("{") || !value.includes('"tokens"')) continue;
      const sourceBreakdown = JSON.parse(value) as StoredBreakdown;
      if (insert) {
        if (!date) throw new Error("daily breakdown INSERT did not bind a date");
        const existing = store.days.find((day) => day.date === date);
        if (existing) {
          // Mirrors ON CONFLICT (submission_id, submitted_device_id, date).
          existing.sourceBreakdown = sourceBreakdown;
        } else {
          store.days.push({
            id: `inserted-${++store.inserted}`,
            date,
            timestampMs: null,
            activeTimeMs: null,
            sourceBreakdown,
          });
        }
        continue;
      }
      if (!rowId) throw new Error("daily breakdown UPDATE did not bind a row id");
      const target = store.days.find((day) => day.id === rowId);
      if (!target) throw new Error(`UPDATE bound unknown row id ${rowId}`);
      target.sourceBreakdown = sourceBreakdown;
    }
  }

  const tx = {
    update: vi.fn(() => {
      const builder = {
        set: vi.fn((payload: Record<string, unknown>) => {
          if (payload && "parserStates" in payload) {
            store.device.parserVersions = payload.parserVersions as Record<
              string,
              number
            >;
            store.device.parserStates = payload.parserStates as Record<
              string,
              unknown
            >;
          }
          return builder;
        }),
        where: vi.fn(() => ({
          returning: vi.fn(() => Promise.resolve([])),
          then: (resolve: (value: unknown) => unknown) => Promise.resolve(resolve(undefined)),
        })),
      };
      return builder;
    }),
    select: vi.fn((columns: Record<string, unknown>) => {
      selectedColumns.push(columns);
      return makeAwaitableBuilder(selectResult(columns, store));
    }),
    insert: vi.fn(() => {
      const builder = {
        values: vi.fn(() => builder),
        onConflictDoUpdate: vi.fn(() => builder),
        returning: vi.fn(() =>
          Promise.resolve([
            {
              id: store.device.id,
              parserVersions: store.device.parserVersions,
              parserStates: store.device.parserStates,
            },
          ]),
        ),
      };
      return builder;
    }),
    execute: vi.fn((sqlArg: unknown) => {
      executedSqlArgs.push(sqlArg);
      applyDailyBreakdownWrite(sqlArg);
      return Promise.resolve();
    }),
    transaction: vi.fn(async (callback: (sp: typeof tx) => Promise<unknown>) =>
      callback(tx),
    ),
  };
  mockState.db.transaction.mockImplementation(
    async (callback: (transaction: typeof tx) => Promise<unknown>) =>
      callback(tx),
  );
  return { executedSqlArgs, selectedColumns };
}

function submissionBody(
  client: string,
  days: Array<{ date: string; tokens: number; messages: number }>,
  retentionFloor?: string,
  fullFamilyScope = true,
) {
  const dates = days.map((day) => day.date).sort();
  const parserVersions = (ANTIGRAVITY_FAMILY as readonly string[]).includes(client)
    ? Object.fromEntries(
        (fullFamilyScope ? ANTIGRAVITY_FAMILY : [client]).map((source) => [source, 1]),
      )
    : { [client]: 1 };
  return {
    device: { id: "dev_1", name: "Device one" },
    meta: {
      generatedAt: "2026-08-10T00:00:00Z",
      version: "4.13.0",
      dateRange: { start: dates[0], end: dates[dates.length - 1] },
    },
    // An unfiltered scan declares all Antigravity family generations even
    // though de-duplication may leave usage attributed to only one source.
    scanScope: {
      parserVersions,
      fullHistory: true,
      ...(retentionFloor
        ? { retentionFloors: { [client]: retentionFloor } }
        : {}),
    },
    summary: { clients: [client] },
    years: [],
    contributions: days.map((day) => ({
      date: day.date,
      clients: [
        {
          client,
          modelId: "gemini-3-pro",
          tokens: {
            input: day.tokens,
            output: 0,
            cacheRead: 0,
            cacheWrite: 0,
            reasoning: 0,
          },
          cost: day.tokens / 1000,
          messages: day.messages,
        },
      ],
    })),
  };
}

function mockSubmit(body: ReturnType<typeof submissionBody>) {
  mockState.authenticatePersonalToken.mockResolvedValue({
    status: "valid",
    tokenId: "token-1",
    userId: "user-1",
    username: "alice",
    displayName: "Alice",
    avatarUrl: null,
    expiresAt: null,
  });
  mockState.validateSubmission.mockReset();
  mockState.validateSubmission.mockReturnValue({
    valid: true,
    errors: [],
    warnings: [],
    data: body,
  });
}

async function post(body: object) {
  return POST(
    new Request("http://localhost:3000/api/submit", {
      method: "POST",
      headers: {
        Authorization: "Bearer tt_valid",
        "Content-Type": "application/json",
      },
      body: JSON.stringify(body),
    }),
  );
}

/**
 * A legacy per-client parser ledger (stateVersion 2) whose credited days are
 * `days`, each a single gemini-3-pro cell with input-only tokens.
 */
function legacyLedger(days: Record<string, { tokens: number; messages: number }>) {
  const cells: Record<string, ClientBreakdownData> = {};
  let tokensTotal = 0;
  let messagesTotal = 0;
  for (const [date, { tokens, messages }] of Object.entries(days)) {
    tokensTotal += tokens;
    messagesTotal += messages;
    cells[date] = {
      tokens,
      cost: tokens / 1000,
      input: tokens,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages,
      models: {
        "gemini-3-pro": {
          tokens,
          cost: tokens / 1000,
          input: tokens,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages,
        },
      },
    };
  }
  return {
    stateVersion: 2,
    version: 1,
    baselineEstablished: true,
    aggregate: {
      tokens: tokensTotal,
      input: tokensTotal,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: messagesTotal,
      inputIncludingCacheRead: tokensTotal,
    },
    days: cells,
    observedDays: cells,
  };
}

// One 12-turn, 240,000-token conversation that ran from the evening of
// 2026-08-07 into 08-09. The old parser dated every turn at the session start;
// the new one dates each turn by its generation timestamp. Re-dating moves
// turns between days -- it does not create them -- so both layouts carry the
// same 240,000 tokens and the same 12 messages.
const SESSION_START_DATING = [
  { date: "2026-08-07", tokens: 240_000, messages: 12 },
];
const PER_GENERATION_DATING = [
  { date: "2026-08-07", tokens: 40_000, messages: 2 },
  { date: "2026-08-08", tokens: 120_000, messages: 6 },
  { date: "2026-08-09", tokens: 80_000, messages: 4 },
];

async function submitOldThenNew(client: string) {
  const store = newStore();

  installTx(store);
  const oldBody = submissionBody(client, SESSION_START_DATING);
  mockSubmit(oldBody);
  const first = await post(oldBody);
  expect(first.status).toBe(200);
  const firstJson = await first.json();

  installTx(store);
  const newBody = submissionBody(client, PER_GENERATION_DATING);
  mockSubmit(newBody);
  const second = await post(newBody);
  expect(second.status).toBe(200);
  const secondJson = await second.json();

  return { store, firstJson, secondJson };
}

describe("POST /api/submit Antigravity family high-water", () => {
  it("registers antigravity-cli at the generation the current CLI declares", () => {
    // Generation 1 only ever moved a token to a different day. Generation 2
    // counts the same history differently, so it is registered, and
    // `planAntigravityTransition` keeps accepting generation 1 from a device
    // that has not moved on. Registering 2 alone would freeze every submit
    // from every shipped CLI, which is why the tests below still submit 1.
    expect(SUPPORTED_VERSIONED_PARSERS["antigravity-cli"]).toBe(2);
  });

  it("does not raise the stored total when a session is re-dated per generation", async () => {
    const { store, firstJson, secondJson } = await submitOldThenNew(
      "antigravity-cli",
    );

    // The old-dating submit stores the whole session on its start day and
    // establishes the Antigravity family baseline at that total.
    expect(firstJson.metrics.totalTokens).toBe(240_000);

    // The re-dated rescan carries the SAME 240,000 tokens, so the family
    // layout is replaced with its current dates without adding any usage.
    expect(secondJson.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days.map((day) => day.date).sort()).toEqual([
      "2026-08-07",
      "2026-08-08",
      "2026-08-09",
    ]);
    expect(store.days.map((day) => day.sourceBreakdown["antigravity-cli"].tokens).sort((a, b) => a - b)).toEqual([
      40_000,
      80_000,
      120_000,
    ]);

    // All source generations are persisted together so a copied response
    // cannot acquire a fresh client-specific baseline later.
    for (const client of ANTIGRAVITY_FAMILY) {
      expect(store.device.parserVersions[client]).toBe(1);
      expect(store.device.parserStates[client]).toBeUndefined();
    }
  });

  it("still credits genuinely new antigravity-cli usage after the re-dating", async () => {
    const { store } = await submitOldThenNew("antigravity-cli");

    installTx(store);
    const grown = submissionBody("antigravity-cli", [
      ...PER_GENERATION_DATING,
      { date: "2026-08-10", tokens: 55_000, messages: 3 },
    ]);
    mockSubmit(grown);
    const response = await post(grown);
    expect(response.status).toBe(200);
    const json = await response.json();

    // Only the real growth is credited, on the day it happened.
    expect(json.metrics.totalTokens).toBe(295_000);
    expect(
      store.days.find((day) => day.date === "2026-08-10")?.sourceBreakdown[
        "antigravity-cli"
      ].tokens,
    ).toBe(55_000);
  });

  it("credits later growth even when the original stored cell is still larger", async () => {
    const { store } = await submitOldThenNew("antigravity-cli");
    const grown = submissionBody("antigravity-cli", [
      { date: "2026-08-07", tokens: 60_000, messages: 3 },
      { date: "2026-08-08", tokens: 120_000, messages: 6 },
      { date: "2026-08-09", tokens: 80_000, messages: 4 },
    ]);

    installTx(store);
    mockSubmit(grown);
    const response = await post(grown);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(260_000);
    expect(storedTokens(store)).toBe(260_000);
    expect(
      store.days.find((day) => day.date === "2026-08-07")?.sourceBreakdown[
        "antigravity-cli"
      ].tokens,
    ).toBe(60_000);

    // The credited ledger, not the parser's cellwise envelope, is the next
    // lifetime baseline. Replaying the same snapshot therefore adds nothing.
    installTx(store);
    mockSubmit(grown);
    const replay = await post(grown);
    expect(replay.status).toBe(200);
    expect((await replay.json()).metrics.totalTokens).toBe(260_000);
    expect(storedTokens(store)).toBe(260_000);
  });

  it("credits extension growth once after a lossless CLI transcript fallback", async () => {
    const store = newStore();
    const submit = async (output: number, reasoning: number, expected: number) => {
      const body = submissionBody("antigravity-cli", [
        { date: "2026-08-07", tokens: 100, messages: 1 },
      ]);
      body.scanScope.parserVersions = Object.fromEntries(
        ANTIGRAVITY_FAMILY.map((client) => [client, SUPPORTED_VERSIONED_PARSERS[client]]),
      );
      const clients = body.contributions[0].clients;
      const cli = clients[0];
      cli.cost = 1;
      cli.tokens.output = output;
      cli.tokens.reasoning = reasoning;
      if (reasoning === 0) {
        body.summary.clients.push("antigravity-extension");
        clients.push({
          ...cli,
          client: "antigravity-extension",
          tokens: { ...cli.tokens, output: 5 },
        });
      }

      installTx(store);
      mockSubmit(body);
      const response = await post(body);
      expect(response.status).toBe(200);
      expect((await response.json()).metrics.totalTokens).toBe(expected);
      expect(storedTokens(store)).toBe(expected);
    };

    await submit(20, 10, 130);
    await submit(29, 0, 130);
    expect(store.days[0].sourceBreakdown["antigravity-cli"]).toMatchObject({
      output: 20, reasoning: 10,
    });
    await submit(30, 0, 235);
    expect(store.days[0].sourceBreakdown).toMatchObject({
      "antigravity-cli": { output: 30, reasoning: 0, tokens: 130 },
      "antigravity-extension": { tokens: 105 },
    });
    await submit(30, 0, 235);
  });

  it("reports the deficit when the store ages history out from under the high-water", async () => {
    const store = newStore();
    installTx(store);
    const first = submissionBody("antigravity-cli", SESSION_START_DATING);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    // The CLI keeps a rolling conversation store, so weeks later a full scan
    // no longer reaches the credited session at all: it reports 90,000
    // genuinely new tokens against a 240,000 credited lifetime.
    installTx(store);
    const aged = submissionBody("antigravity-cli", [
      { date: "2026-09-01", tokens: 90_000, messages: 5 },
    ]);
    mockSubmit(aged);
    const response = await post(aged);
    expect(response.status).toBe(200);
    const json = await response.json();

    // The bound holds, which is the point of the registry entry: a snapshot
    // below the credited lifetime is indistinguishable from a re-attribution.
    expect(json.metrics.totalTokens).toBe(240_000);
    expect(store.days.map((day) => day.date)).toEqual(["2026-08-07"]);

    // What must not happen silently. Without the warning this response is
    // identical to one that stored everything.
    expect(
      json.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
  });

  it("keeps the lifetime bound when an unverified retention floor clears the stored days", async () => {
    const store = newStore();
    installTx(store);
    const first = submissionBody("antigravity-cli", SESSION_START_DATING);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    // A client-controlled floor cannot establish that the old session was
    // actually pruned rather than moved to this newly dated cell.
    installTx(store);
    const aged = submissionBody(
      "antigravity-cli",
      [{ date: "2026-09-01", tokens: 90_000, messages: 5 }],
      "2026-09-01",
    );
    mockSubmit(aged);
    const response = await post(aged);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(240_000);
    expect(store.days.map((day) => day.date)).toEqual(["2026-08-07"]);
    expect(
      (json.warnings ?? []).some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
  });

  it("freezes every family source when the incoming snapshot no longer covers its credited usage", async () => {
    const store = newStore();
    const first = submissionBody("antigravity-cli", SESSION_START_DATING);
    installTx(store);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    const smaller = submissionBody("antigravity-cli", [
      { date: "2026-09-01", tokens: 90_000, messages: 20 },
    ], "2026-08-07");
    installTx(store);
    mockSubmit(smaller);
    const response = await post(smaller);
    expect(response.status).toBe(200);
    const json = await response.json();
    expect(json.metrics.totalTokens).toBe(240_000);
    expect(store.days.map((day) => day.date)).toEqual(["2026-08-07"]);
    expect(json.warnings).toEqual(expect.arrayContaining([
      expect.stringContaining("Preserved Antigravity sources together"),
    ]));
  });

  it("credits nothing when a re-attribution happens under a retention floor", async () => {
    const store = newStore();
    installTx(store);
    const first = submissionBody("antigravity-cli", SESSION_START_DATING);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    // The floor is derived from session start times still on disk, so a
    // re-dated session keeps its own start: the floor does not advance past
    // the credited day and the lifetime bound still sees all 240,000.
    installTx(store);
    const rescan = submissionBody(
      "antigravity-cli",
      PER_GENERATION_DATING,
      "2026-08-07",
    );
    mockSubmit(rescan);
    const response = await post(rescan);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(240_000);
  });

  it("ignores a retention floor contradicted by an older incoming day", async () => {
    const store = newStore();
    const first = submissionBody("antigravity-cli", [
      { date: "2026-08-07", tokens: 100_000, messages: 5 },
      { date: "2026-08-08", tokens: 200_000, messages: 5 },
    ]);
    installTx(store);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    const moved = submissionBody("antigravity-cli", [
      { date: "2026-08-07", tokens: 100_000, messages: 5 },
      { date: "2026-09-01", tokens: 200_000, messages: 5 },
    ], "2026-08-08");
    for (let replay = 0; replay < 2; replay++) {
      installTx(store);
      mockSubmit(moved);
      const response = await post(moved);
      expect(response.status).toBe(200);
      expect((await response.json()).metrics.totalTokens).toBe(300_000);
      expect(store.days.map(({ date }) => date).sort()).toEqual(["2026-08-07", "2026-09-01"]);
    }
  });

  it("freezes a deficit in any single coverage field while every other field still covers", async () => {
    // The family check compares all seven COVERAGE_FIELDS, not just `tokens`.
    // A snapshot can therefore carry the SAME token total while losing only
    // cacheRead, reasoning, or messages, which must still freeze. Driving each
    // field below its baseline on its own keeps a regression that narrows the
    // comparison to `tokens` from passing unnoticed.
    const richCell = (over: Partial<Record<string, number>> = {}) => {
      const tokenFields = {
        input: 40_000,
        output: 30_000,
        cacheRead: 20_000,
        cacheWrite: 10_000,
        reasoning: 20_000,
        ...over,
      };
      return { tokens: tokenFields, messages: over.messages ?? 12 };
    };

    const bodyFor = (cell: ReturnType<typeof richCell>, generatedAt: string) => ({
      device: { id: "dev_1", name: "Device one" },
      meta: {
        generatedAt,
        version: "4.13.0",
        dateRange: { start: "2026-08-07", end: "2026-08-07" },
      },
      scanScope: {
        parserVersions: Object.fromEntries(
          ANTIGRAVITY_FAMILY.map((source) => [source, 1]),
        ),
        fullHistory: true,
      },
      summary: { clients: ["antigravity-cli"] },
      years: [],
      contributions: [
        {
          date: "2026-08-07",
          clients: [
            {
              client: "antigravity-cli",
              modelId: "gemini-3-pro",
              tokens: cell.tokens,
              cost: 120,
              messages: cell.messages,
            },
          ],
        },
      ],
    });

    const baselineCell = richCell();
    const baselineTokens = Object.values(baselineCell.tokens).reduce(
      (sum, value) => sum + value,
      0,
    );

    // Each case regresses exactly one field while holding the lifetime token
    // sum at the baseline, so `tokens` alone cannot explain the freeze. The
    // derived `tokens` total is itself the sum of the five token fields (see
    // TOKEN_FIELDS in parserHighWater), so it cannot regress on its own and
    // needs no case of its own.
    const cases: Array<{ field: string; cell: ReturnType<typeof richCell> }> = [
      { field: "cacheRead", cell: richCell({ cacheRead: 10_000, output: 40_000 }) },
      { field: "reasoning", cell: richCell({ reasoning: 10_000, input: 50_000 }) },
      { field: "cacheWrite", cell: richCell({ cacheWrite: 0, input: 50_000 }) },
      { field: "input", cell: richCell({ input: 30_000, output: 40_000 }) },
      { field: "output", cell: richCell({ output: 20_000, input: 50_000 }) },
      { field: "messages", cell: richCell({ messages: 4 }) },
    ];

    for (const { field, cell } of cases) {
      const store = newStore();
      installTx(store);
      const first = bodyFor(baselineCell, "2026-08-10T00:00:00Z");
      mockSubmit(first);
      expect((await post(first)).status).toBe(200);
      expect(storedTokens(store)).toBe(baselineTokens);

      installTx(store);
      const regressed = bodyFor(cell, "2026-09-02T00:00:00Z");
      mockSubmit(regressed);
      const response = await post(regressed);
      expect(response.status).toBe(200);
      const json = await response.json();

      // Stored history is preserved at the credited baseline for every field.
      expect(json.metrics.totalTokens, `${field} deficit must not reduce tokens`).toBe(
        baselineTokens,
      );
      expect(storedTokens(store), `${field} deficit must not reduce stored tokens`).toBe(
        baselineTokens,
      );
      const stored = store.days.find((day) => day.date === "2026-08-07")
        ?.sourceBreakdown["antigravity-cli"];
      expect(stored?.messages, `${field} deficit must not reduce messages`).toBe(
        baselineCell.messages,
      );
      // Assert EVERY token field, not just the one this case regressed: a
      // comparator that drops a single field from COVERAGE_FIELDS must fail
      // here rather than passing because no assertion happened to watch it.
      for (const tokenField of [
        "input",
        "output",
        "cacheRead",
        "cacheWrite",
        "reasoning",
      ] as const) {
        expect(
          stored?.[tokenField],
          `${field} deficit must not reduce ${tokenField}`,
        ).toBe(baselineCell.tokens[tokenField]);
      }
    }
  });

  it("does not inflate or compound stored tokens when pruned history re-dates forward across adjacent or anchored days", async () => {
    // 1. Adjacent-day walk under deficit: 240,000 on 08-07 followed by a
    // pruned 150,000 block walking across 08-08, 08-09, 08-10 must hold 240,000.
    const adjacentStore = newStore();
    installTx(adjacentStore);
    const firstAdjacent = submissionBody("antigravity-cli", [
      { date: "2026-08-07", tokens: 240_000, messages: 10 },
    ]);
    mockSubmit(firstAdjacent);
    expect((await post(firstAdjacent)).status).toBe(200);
    expect(storedTokens(adjacentStore)).toBe(240_000);

    for (const date of ["2026-08-08", "2026-08-09", "2026-08-10"]) {
      installTx(adjacentStore);
      const step = submissionBody(
        "antigravity-cli",
        [{ date, tokens: 150_000, messages: 6 }],
        date,
      );
      mockSubmit(step);
      const response = await post(step);
      expect(response.status).toBe(200);
      const json = await response.json();
      expect(json.metrics.totalTokens).toBe(240_000);
      expect(storedTokens(adjacentStore)).toBe(240_000);
      expect(adjacentStore.days.map((d) => d.date)).toEqual(["2026-08-07"]);
      expect(
        adjacentStore.days[0].sourceBreakdown["antigravity-cli"].tokens,
      ).toBe(240_000);
    }

    // 2. Retained-anchor walk under deficit: keeping 08-05 retained while a
    // 50,000 block walks forward across 08-08, 08-09, 08-10 must hold 240,000.
    const anchoredStore = newStore();
    installTx(anchoredStore);
    const firstAnchored = submissionBody("antigravity-cli", [
      { date: "2026-08-05", tokens: 100_000, messages: 5 },
      { date: "2026-08-07", tokens: 140_000, messages: 7 },
    ]);
    mockSubmit(firstAnchored);
    expect((await post(firstAnchored)).status).toBe(200);
    expect(storedTokens(anchoredStore)).toBe(240_000);

    for (const date of ["2026-08-08", "2026-08-09", "2026-08-10"]) {
      installTx(anchoredStore);
      const step = submissionBody(
        "antigravity-cli",
        [
          { date: "2026-08-05", tokens: 80_000, messages: 4 },
          { date, tokens: 50_000, messages: 2 },
        ],
        "2026-08-05",
      );
      mockSubmit(step);
      const response = await post(step);
      expect(response.status).toBe(200);
      const json = await response.json();
      expect(json.metrics.totalTokens).toBe(240_000);
      expect(storedTokens(anchoredStore)).toBe(240_000);
      expect(anchoredStore.days.map((d) => d.date).sort()).toEqual([
        "2026-08-05",
        "2026-08-07",
      ]);
      expect(
        anchoredStore.days.find((d) => d.date === "2026-08-05")
          ?.sourceBreakdown["antigravity-cli"].tokens,
      ).toBe(100_000);
      expect(
        anchoredStore.days.find((d) => d.date === "2026-08-07")
          ?.sourceBreakdown["antigravity-cli"].tokens,
      ).toBe(140_000);
    }
  });

  it("separately preserves and credits distinct Antigravity family sources (CLI and Extension)", async () => {
    const store = newStore();
    installTx(store);
    const first = {
      device: { id: "dev_1", name: "Device one" },
      meta: {
        generatedAt: "2026-08-10T00:00:00Z",
        version: "4.13.0",
        dateRange: { start: "2026-08-07", end: "2026-08-07" },
      },
      scanScope: {
        parserVersions: Object.fromEntries(ANTIGRAVITY_FAMILY.map((c) => [c, 1])),
        fullHistory: true,
      },
      summary: { clients: ["antigravity-cli", "antigravity-extension"] },
      years: [],
      contributions: [
        {
          date: "2026-08-07",
          clients: [
            {
              client: "antigravity-cli",
              modelId: "gemini-3-pro",
              tokens: {
                input: 60_000,
                output: 15_000,
                cacheRead: 10_000,
                cacheWrite: 5_000,
                reasoning: 10_000,
              },
              cost: 100,
              messages: 5,
            },
            {
              client: "antigravity-extension",
              modelId: "gemini-3-pro",
              tokens: {
                input: 80_000,
                output: 25_000,
                cacheRead: 15_000,
                cacheWrite: 10_000,
                reasoning: 10_000,
              },
              cost: 140,
              messages: 7,
            },
          ],
        },
      ],
    };
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    // 1. Deficit snapshot across total and all token fields
    // (150k on 08-07 + 80k on 09-01 = 230k < 240k):
    // freezes both family sources together without crediting the deficit day.
    installTx(store);
    const deficit = {
      device: { id: "dev_1", name: "Device one" },
      meta: {
        generatedAt: "2026-09-02T00:00:00Z",
        version: "4.13.0",
        dateRange: { start: "2026-08-07", end: "2026-09-01" },
      },
      scanScope: {
        parserVersions: Object.fromEntries(ANTIGRAVITY_FAMILY.map((c) => [c, 1])),
        fullHistory: true,
      },
      summary: { clients: ["antigravity-cli", "antigravity-extension"] },
      years: [],
      contributions: [
        {
          date: "2026-08-07",
          clients: [
            {
              client: "antigravity-cli",
              modelId: "gemini-3-pro",
              tokens: {
                input: 35_000,
                output: 10_000,
                cacheRead: 5_000,
                cacheWrite: 5_000,
                reasoning: 5_000,
              },
              cost: 60,
              messages: 3,
            },
            {
              client: "antigravity-extension",
              modelId: "gemini-3-pro",
              tokens: {
                input: 50_000,
                output: 15_000,
                cacheRead: 10_000,
                cacheWrite: 5_000,
                reasoning: 10_000,
              },
              cost: 90,
              messages: 4,
            },
          ],
        },
        {
          date: "2026-09-01",
          clients: [
            {
              client: "antigravity-cli",
              modelId: "gemini-3-pro",
              tokens: {
                input: 30_000,
                output: 10_000,
                cacheRead: 5_000,
                cacheWrite: 2_000,
                reasoning: 3_000,
              },
              cost: 50,
              messages: 2,
            },
            {
              client: "antigravity-extension",
              modelId: "gemini-3-pro",
              tokens: {
                input: 15_000,
                output: 5_000,
                cacheRead: 5_000,
                cacheWrite: 2_000,
                reasoning: 3_000,
              },
              cost: 30,
              messages: 2,
            },
          ],
        },
      ],
    };
    mockSubmit(deficit);
    const deficitRes = await post(deficit);
    expect(deficitRes.status).toBe(200);
    const deficitJson = await deficitRes.json();
    expect(deficitJson.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days.map((d) => d.date)).toEqual(["2026-08-07"]);
    expect(store.days[0].sourceBreakdown["antigravity-cli"].tokens).toBe(100_000);
    expect(store.days[0].sourceBreakdown["antigravity-extension"].tokens).toBe(140_000);

    // 2. Field-isolated deficit: total tokens exceed baseline (250k >= 240k),
    // but a specific coverage field (reasoning 5k < 20k, output 25k < 40k) falls below.
    // The seven-field family check must refuse the replacement and freeze.
    installTx(store);
    const fieldDeficit = {
      ...deficit,
      contributions: [
        {
          date: "2026-08-07",
          clients: [
            {
              client: "antigravity-cli",
              modelId: "gemini-3-pro",
              tokens: {
                input: 85_000,
                output: 10_000,
                cacheRead: 10_000,
                cacheWrite: 5_000,
                reasoning: 5_000,
              },
              cost: 115,
              messages: 5,
            },
            {
              client: "antigravity-extension",
              modelId: "gemini-3-pro",
              tokens: {
                input: 95_000,
                output: 15_000,
                cacheRead: 15_000,
                cacheWrite: 10_000,
                reasoning: 0,
              },
              cost: 135,
              messages: 7,
            },
          ],
        },
      ],
    };
    mockSubmit(fieldDeficit);
    const fieldDeficitRes = await post(fieldDeficit);
    expect(fieldDeficitRes.status).toBe(200);
    const fieldDeficitJson = await fieldDeficitRes.json();
    expect(fieldDeficitJson.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days.map((d) => d.date)).toEqual(["2026-08-07"]);

    // 3. Covering snapshot (240k on 08-07 + 80k on 09-01 = 320k) where all
    // seven coverage fields cover or exceed their credited baseline:
    // credits CLI and Extension separately and holds per-day breakdown on replay.
    const covering = {
      ...deficit,
      contributions: [
        first.contributions[0],
        deficit.contributions[1],
      ],
    };
    for (let replay = 0; replay < 2; replay++) {
      installTx(store);
      mockSubmit(covering);
      const response = await post(covering);
      expect(response.status).toBe(200);
      const json = await response.json();
      expect(json.metrics.totalTokens).toBe(320_000);
      expect(storedTokens(store)).toBe(320_000);
      expect(store.days.map((d) => d.date).sort()).toEqual(["2026-08-07", "2026-09-01"]);

      const day0807 = store.days.find((d) => d.date === "2026-08-07")!;
      expect(day0807.sourceBreakdown["antigravity-cli"].tokens).toBe(100_000);
      expect(day0807.sourceBreakdown["antigravity-extension"].tokens).toBe(140_000);

      const day0901 = store.days.find((d) => d.date === "2026-09-01")!;
      expect(day0901.sourceBreakdown["antigravity-cli"].tokens).toBe(50_000);
      expect(day0901.sourceBreakdown["antigravity-extension"].tokens).toBe(30_000);
    }
  });

  it("still inflates for a client that is legitimately not registered", async () => {
    // Claude's parser does not re-attribute submitted history, so it is not in
    // SUPPORTED_VERSIONED_PARSERS and takes the plain day-by-day merge path.
    // Feeding it the identical two payloads shows what that path does with a
    // re-attribution -- and therefore that the registry entry, not anything
    // else in the route, is what holds the antigravity-cli total flat.
    expect(SUPPORTED_VERSIONED_PARSERS.claude).toBeUndefined();

    const { store, firstJson, secondJson } = await submitOldThenNew("claude");

    expect(firstJson.metrics.totalTokens).toBe(240_000);

    // The merge guard refuses the decrease on the session-start day and the
    // two generation days are inserted on top: 240,000 of truth stored as
    // 440,000, with no correction path.
    expect(secondJson.metrics.totalTokens).toBe(440_000);
    expect(storedTokens(store)).toBe(440_000);
    expect(store.days.map((day) => day.date).sort()).toEqual([
      "2026-08-07",
      "2026-08-08",
      "2026-08-09",
    ]);
    expect(
      secondJson.warnings.some((warning: string) =>
        warning.includes("Preserved claude"),
      ),
    ).toBe(true);
  });
});

describe("POST /api/submit Antigravity source-family re-attribution", () => {
  it("registers antigravity at the generation the current CLI declares", () => {
    expect(SUPPORTED_VERSIONED_PARSERS.antigravity).toBe(2);
  });

  it("registers Antigravity IDE Extensions at generation 2", () => {
    expect(SUPPORTED_VERSIONED_PARSERS["antigravity-extension"]).toBe(2);
  });

  it("does not count a response again when its source changes to the IDE extension", async () => {
    const store = newStore();
    const desktopBody = submissionBody("antigravity", SESSION_START_DATING);
    installTx(store);
    mockSubmit(desktopBody);
    expect((await post(desktopBody)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const extensionBody = submissionBody(
      "antigravity-extension",
      SESSION_START_DATING,
    );
    installTx(store);
    mockSubmit(extensionBody);
    const response = await post(extensionBody);
    expect(response.status).toBe(200);
    expect((await response.json()).metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days).toHaveLength(1);
    expect(store.days[0].sourceBreakdown.antigravity).toBeUndefined();
    expect(
      store.days[0].sourceBreakdown["antigravity-extension"].tokens,
    ).toBe(240_000);
    for (const client of ANTIGRAVITY_FAMILY) {
      expect(store.device.parserVersions[client]).toBe(1);
      expect(store.device.parserStates[client]).toBeUndefined();
    }
  });

  it("preserves legacy client high-water state until the family snapshot covers it", async () => {
    const store = newStore();
    const initial = submissionBody("antigravity-cli", SESSION_START_DATING);
    installTx(store);
    mockSubmit(initial);
    expect((await post(initial)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const highWaterCell: ClientBreakdownData = {
      tokens: 300_000,
      cost: 0,
      input: 300_000,
      output: 0,
      cacheRead: 0,
      cacheWrite: 0,
      reasoning: 0,
      messages: 15,
      models: {
        "gemini-3-pro": {
          tokens: 300_000,
          cost: 0,
          input: 300_000,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          reasoning: 0,
          messages: 15,
        },
      },
    };
    const previousState = {
      stateVersion: 2,
      version: 1,
      baselineEstablished: true,
      aggregate: {
        tokens: 300_000,
        input: 300_000,
        output: 0,
        cacheRead: 0,
        cacheWrite: 0,
        reasoning: 0,
        messages: 15,
        inputIncludingCacheRead: 300_000,
      },
      days: { "2026-08-07": highWaterCell },
      observedDays: { "2026-08-07": highWaterCell },
    };
    store.device.parserStates["antigravity-cli"] = previousState;

    const underCovered = submissionBody(
      "antigravity-extension",
      SESSION_START_DATING,
    );
    installTx(store);
    mockSubmit(underCovered);
    const underCoveredResponse = await post(underCovered);
    expect(underCoveredResponse.status).toBe(200);
    const underCoveredJson = await underCoveredResponse.json();
    expect(underCoveredJson.metrics.totalTokens).toBe(240_000);
    expect(store.days.map((day) => day.date)).toEqual(["2026-08-07"]);
    expect(store.days[0].sourceBreakdown["antigravity-cli"].tokens).toBe(
      240_000,
    );
    expect(store.device.parserStates["antigravity-cli"]).toEqual(previousState);
    expect(
      underCoveredJson.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);

    const covered = submissionBody("antigravity-extension", [
      { date: "2026-08-10", tokens: 320_000, messages: 16 },
    ]);
    installTx(store);
    mockSubmit(covered);
    const coveredResponse = await post(covered);
    expect(coveredResponse.status).toBe(200);
    expect((await coveredResponse.json()).metrics.totalTokens).toBe(320_000);
    expect(storedTokens(store)).toBe(320_000);
    expect(store.device.parserStates["antigravity-cli"]).toBeUndefined();
  });

  it("replaces (not freezes) when both legacy ledgers hold the same response", async () => {
    // Pre-transition device: the same 240,000-token response was submitted
    // from two family surfaces, so it sits in both legacy parser ledgers
    // while the stored day breakdown holds one copy. The identical
    // (date, model) cell proves the overlap and counts once, so the first
    // full-history family snapshot covering 240,000 must replace the layout
    // -- not freeze against a summed 480,000.
    const store = newStore();
    const initial = submissionBody("antigravity-cli", SESSION_START_DATING);
    installTx(store);
    mockSubmit(initial);
    expect((await post(initial)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const sameResponse = { "2026-08-07": { tokens: 240_000, messages: 12 } };
    store.device.parserStates["antigravity"] = legacyLedger(sameResponse);
    store.device.parserStates["antigravity-cli"] = legacyLedger(sameResponse);

    const transition = submissionBody(
      "antigravity-extension",
      SESSION_START_DATING,
    );
    installTx(store);
    mockSubmit(transition);
    const response = await post(transition);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    // Replace mode reconciles the family with a "Reconciled" notice; the
    // freeze-mode "Preserved" warning must NOT appear.
    expect(
      json.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(false);
    expect(store.days.map((day) => day.date)).toEqual(["2026-08-07"]);
    expect(
      store.days[0].sourceBreakdown["antigravity-extension"].tokens,
    ).toBe(240_000);
    expect(store.device.parserStates["antigravity"]).toBeUndefined();
    expect(store.device.parserStates["antigravity-cli"]).toBeUndefined();
  });

  it("replaces a covered snapshot below the summed bound when the ledgers overlap", async () => {
    // Same dual-ledger device. The snapshot totals 360,000, strictly between
    // the proven single-copy coverage (240,000) and the summed ledgers
    // (480,000). With the overlap counted once it replaces and credits
    // 360,000; summing the ledgers would freeze it at the stored 240,000.
    const store = newStore();
    const initial = submissionBody("antigravity-cli", SESSION_START_DATING);
    installTx(store);
    mockSubmit(initial);
    expect((await post(initial)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const sameResponse = { "2026-08-07": { tokens: 240_000, messages: 12 } };
    store.device.parserStates["antigravity"] = legacyLedger(sameResponse);
    store.device.parserStates["antigravity-cli"] = legacyLedger(sameResponse);

    const grown = submissionBody("antigravity-extension", [
      { date: "2026-08-07", tokens: 200_000, messages: 10 },
      { date: "2026-08-10", tokens: 160_000, messages: 8 },
    ]);
    installTx(store);
    mockSubmit(grown);
    const response = await post(grown);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(360_000);
    expect(storedTokens(store)).toBe(360_000);
    expect(
      json.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(false);
    expect(store.days.map((day) => day.date).sort()).toEqual([
      "2026-08-07",
      "2026-08-10",
    ]);
    expect(store.device.parserStates["antigravity"]).toBeUndefined();
    expect(store.device.parserStates["antigravity-cli"]).toBeUndefined();
  });

  it("replaces when the two legacy ledgers date one conversation differently", async () => {
    // Re-dated overlap: the desktop ledger holds the conversation at its
    // session start (08-07) and the CLI ledger per generation (08-07..08-09).
    // No (date, model) cell matches, but both record the same 240,000-token,
    // 12-message lifetime on the same models with a shared date, so they are
    // one lifetime and a correct 240,000 snapshot must replace, not freeze
    // against a summed 480,000.
    const store = newStore();
    const initial = submissionBody("antigravity-cli", SESSION_START_DATING);
    installTx(store);
    mockSubmit(initial);
    expect((await post(initial)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const dated = (days: typeof PER_GENERATION_DATING) =>
      Object.fromEntries(
        days.map(({ date, tokens, messages }) => [date, { tokens, messages }]),
      );
    store.device.parserStates["antigravity"] = legacyLedger(dated(SESSION_START_DATING));
    store.device.parserStates["antigravity-cli"] = legacyLedger(dated(PER_GENERATION_DATING));

    const transition = submissionBody("antigravity-extension", SESSION_START_DATING);
    installTx(store);
    mockSubmit(transition);
    const response = await post(transition);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(storedTokens(store)).toBe(240_000);
    expect(
      json.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(false);
    expect(store.device.parserStates["antigravity"]).toBeUndefined();
    expect(store.device.parserStates["antigravity-cli"]).toBeUndefined();
  });

  it("freezes instead of dropping credit when legacy ledgers hold distinct usage", async () => {
    // Separate sessions: the desktop ledger credited 240,000 on 08-05 and the
    // CLI ledger 240,000 on 08-07, so the credited lifetime is 480,000 even
    // though only the 08-07 day is retained in stored days. Nothing proves an
    // overlap, so a 360,000 snapshot does not cover the lifetime. It must
    // freeze with the ledgers kept, not replace and silently drop 120,000.
    const store = newStore();
    const initial = submissionBody("antigravity-cli", SESSION_START_DATING);
    installTx(store);
    mockSubmit(initial);
    expect((await post(initial)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const desktop = legacyLedger({ "2026-08-05": { tokens: 240_000, messages: 12 } });
    const cli = legacyLedger({ "2026-08-07": { tokens: 240_000, messages: 12 } });
    store.device.parserStates["antigravity"] = desktop;
    store.device.parserStates["antigravity-cli"] = cli;

    const snapshot = submissionBody("antigravity-extension", [
      { date: "2026-08-07", tokens: 200_000, messages: 10 },
      { date: "2026-08-10", tokens: 160_000, messages: 8 },
    ]);
    installTx(store);
    mockSubmit(snapshot);
    const response = await post(snapshot);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(storedTokens(store)).toBe(240_000);
    expect(store.device.parserStates["antigravity"]).toEqual(desktop);
    expect(store.device.parserStates["antigravity-cli"]).toEqual(cli);
    expect(
      json.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
  });

  it("keeps an unsupported incoming generation so an older parser cannot replace it", async () => {
    const store = newStore();
    const future = submissionBody(
      "antigravity-extension",
      SESSION_START_DATING,
    );
    const futureGeneration =
      SUPPORTED_VERSIONED_PARSERS["antigravity-extension"] + 1;
    future.scanScope.parserVersions["antigravity-extension"] = futureGeneration;

    installTx(store);
    mockSubmit(future);
    const futureResponse = await post(future);
    expect(futureResponse.status).toBe(200);
    expect((await futureResponse.json()).metrics.totalTokens).toBe(0);
    expect(store.device.parserVersions).toEqual({
      "antigravity-extension": futureGeneration,
    });
    expect(store.days).toHaveLength(0);

    const older = submissionBody(
      "antigravity-extension",
      SESSION_START_DATING,
    );
    installTx(store);
    mockSubmit(older);
    const olderResponse = await post(older);
    expect(olderResponse.status).toBe(200);
    const olderJson = await olderResponse.json();
    expect(olderJson.metrics.totalTokens).toBe(0);
    expect(store.device.parserVersions["antigravity-extension"]).toBe(
      futureGeneration,
    );
    expect(store.days).toHaveLength(0);
    expect(
      olderJson.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
  });

  it("freezes a client-filtered scan until the complete Antigravity family is submitted", async () => {
    const store = newStore();
    const desktopBody = submissionBody("antigravity", SESSION_START_DATING);
    installTx(store);
    mockSubmit(desktopBody);
    expect((await post(desktopBody)).status).toBe(200);
    expect(storedTokens(store)).toBe(240_000);

    const filteredExtension = submissionBody(
      "antigravity-extension",
      SESSION_START_DATING,
      undefined,
      false,
    );
    installTx(store);
    mockSubmit(filteredExtension);
    const response = await post(filteredExtension);
    expect(response.status).toBe(200);
    const json = await response.json();
    expect(json.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days[0].sourceBreakdown.antigravity).toBeDefined();
    expect(store.days[0].sourceBreakdown["antigravity-extension"]).toBeUndefined();
    expect(
      json.warnings.some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
  });

  it("keeps the total flat when extension generations move to their event dates", async () => {
    const { store, firstJson, secondJson } = await submitOldThenNew(
      "antigravity-extension",
    );

    expect(firstJson.metrics.totalTokens).toBe(240_000);
    expect(secondJson.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days.map((day) => day.date).sort()).toEqual(
      PER_GENERATION_DATING.map((day) => day.date),
    );
    expect(store.device.parserVersions["antigravity-extension"]).toBe(1);
  });

  it("does not raise the stored total when standalone rows are re-dated", async () => {
    const { store, firstJson, secondJson } = await submitOldThenNew(
      "antigravity",
    );

    expect(firstJson.metrics.totalTokens).toBe(240_000);
    expect(secondJson.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days.map((day) => day.date).sort()).toEqual([
      "2026-08-07",
      "2026-08-08",
      "2026-08-09",
    ]);
    for (const client of ANTIGRAVITY_FAMILY) {
      expect(store.device.parserVersions[client]).toBe(1);
    }
  });

  it("still credits genuinely new antigravity usage after the re-dating", async () => {
    const { store } = await submitOldThenNew("antigravity");

    installTx(store);
    const grown = submissionBody("antigravity", [
      ...PER_GENERATION_DATING,
      { date: "2026-08-10", tokens: 55_000, messages: 3 },
    ]);
    mockSubmit(grown);
    const response = await post(grown);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(295_000);
    expect(
      store.days.find((day) => day.date === "2026-08-10")?.sourceBreakdown
        .antigravity.tokens,
    ).toBe(55_000);
  });
});

describe("POST /api/submit droid snapshot layout", () => {
  function snapshotBody(
    days: Array<{
      date: string;
      costIsComplete: boolean;
      models: Array<{ modelId: string; tokens: number; cost: number; messages: number }>;
    }>,
  ) {
    const body = submissionBody("droid", []);
    const dates = days.map(({ date }) => date).sort();
    return {
      ...body,
      meta: { ...body.meta, dateRange: { start: dates[0], end: dates[dates.length - 1] } },
      contributions: days.map((day) => ({
        date: day.date,
        totals: { costIsComplete: day.costIsComplete },
        clients: day.models.map((model) => ({
          client: "droid",
          modelId: model.modelId,
          tokens: { input: model.tokens, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 },
          cost: model.cost,
          messages: model.messages,
        })),
      })),
    };
  }

  async function submitSnapshot(store: Store, body: ReturnType<typeof snapshotBody>) {
    installTx(store);
    mockSubmit(body);
    const response = await post(body);
    expect(response.status).toBe(200);
    return response.json();
  }

  function expectSnapshotLayout(store: Store, body: ReturnType<typeof snapshotBody>) {
    for (const day of body.contributions) {
      const cell = store.days.find((stored) => stored.date === day.date)!.sourceBreakdown.droid;
      expect(Object.keys(cell.models).sort()).toEqual(day.clients.map(({ modelId }) => modelId).sort());
      for (const client of day.clients) {
        expect(cell.models[client.modelId]).toMatchObject({
          tokens: client.tokens.input,
          input: client.tokens.input,
          messages: client.messages,
        });
      }
      const models = Object.values(cell.models);
      expect(cell.tokens).toBe(models.reduce((sum, model) => sum + model.tokens, 0));
      expect(cell.messages).toBe(models.reduce((sum, model) => sum + model.messages, 0));
      expect(cell.cost).toBeCloseTo(models.reduce((sum, model) => sum + model.cost, 0), 8);
    }
  }

  const originalSnapshot = () => snapshotBody([{
    date: "2026-08-07",
    costIsComplete: false,
    models: [
      { modelId: "gemini-3-pro", tokens: 100_000, cost: 100, messages: 2 },
      { modelId: "unknown", tokens: 2, cost: 0, messages: 2 },
    ],
  }]);

  it.each([false, true])("reconciles overlapping partially priced days once per lifetime (legacy=%s)", async (legacy) => {
    const store = newStore();
    await submitSnapshot(store, originalSnapshot());
    if (legacy) {
      store.device.parserVersions = {};
      store.device.parserStates = {};
    }
    const rewritten = snapshotBody([
      { date: "2026-08-07", costIsComplete: false, models: [
        { modelId: "gemini-3-pro", tokens: 40_000, cost: 40, messages: 1 },
        { modelId: "unknown", tokens: 1, cost: 0, messages: 1 },
      ] },
      { date: "2026-08-08", costIsComplete: false, models: [
        { modelId: "gemini-3-pro", tokens: 60_000, cost: 60, messages: 1 },
        { modelId: "unknown", tokens: 1, cost: 0, messages: 1 },
      ] },
    ]);
    for (let replay = 0; replay < 3; replay++) {
      const json = await submitSnapshot(store, rewritten);
      expectSnapshotLayout(store, rewritten);
      expect(storedTokens(store)).toBe(100_002);
      expect(storedCost(store)).toBe(100);
      expect(json.metrics.totalCost).toBe(100);
      expect(store.days.every(({ sourceBreakdown }) => sourceBreakdown.droid.provenance?.costIsComplete === false)).toBe(true);
    }
  });

  it("removes moved models from an incomplete source day without duplicating their cost", async () => {
    const store = newStore();
    await submitSnapshot(store, originalSnapshot());
    const rewritten = snapshotBody([
      { date: "2026-08-07", costIsComplete: false, models: [
        { modelId: "unknown", tokens: 2, cost: 0, messages: 2 },
      ] },
      { date: "2026-08-08", costIsComplete: true, models: [
        { modelId: "gemini-3-pro", tokens: 100_000, cost: 100, messages: 2 },
      ] },
    ]);
    for (let replay = 0; replay < 2; replay++) {
      await submitSnapshot(store, rewritten);
      expectSnapshotLayout(store, rewritten);
      expect(storedCost(store)).toBe(100);
    }
  });

  it("keeps only the lifetime deficit across replays and clears it when pricing recovers", async () => {
    const store = newStore();
    await submitSnapshot(store, originalSnapshot());
    const rewritten = snapshotBody([
      { date: "2026-08-07", costIsComplete: false, models: [
        { modelId: "gemini-3-pro", tokens: 40_000, cost: 10, messages: 1 },
        { modelId: "unknown", tokens: 1, cost: 0, messages: 1 },
      ] },
      { date: "2026-08-08", costIsComplete: false, models: [
        { modelId: "gemini-3-pro", tokens: 60_000, cost: 20, messages: 1 },
        { modelId: "unknown", tokens: 1, cost: 0, messages: 1 },
      ] },
    ]);
    await submitSnapshot(store, rewritten);
    expect(storedCost(store)).toBeCloseTo(100, 8);
    expectSnapshotLayout(store, rewritten);
    const beforeReplay = structuredClone(store.days);
    await submitSnapshot(store, rewritten);
    expect(store.days).toEqual(beforeReplay);

    // A complete resubmit supplies the authoritative price and may correct
    // a prior floor downward, including cost inflated by the old merge.
    for (const day of rewritten.contributions) day.totals.costIsComplete = true;
    await submitSnapshot(store, rewritten);
    expect(storedCost(store)).toBe(30);
    expectSnapshotLayout(store, rewritten);
    expect(store.days.every(({ sourceBreakdown }) => sourceBreakdown.droid.provenance?.costIsComplete !== false)).toBe(true);
  });

  it("keeps rounding residuals on the same dates and models after new rows become updates", async () => {
    const store = newStore();
    const models = ["z-model", "a-model", "m-model", "b-model"].map((modelId) => ({
      modelId, tokens: 1, cost: 0, messages: 1,
    }));
    const original = snapshotBody([{
      date: "2026-08-07", costIsComplete: false,
      models: models.map((model, index) => ({ ...model, cost: index === 0 ? 0.0014 : 0 })),
    }]);
    await submitSnapshot(store, original);
    const rewritten = snapshotBody(["2026-08-07", "2026-08-08", "2026-08-09", "2026-08-10"].map((date) => ({
      date, costIsComplete: false, models,
    })));
    await submitSnapshot(store, rewritten);
    expect(storedCost(store)).toBeCloseTo(0.0014, 10);
    expectSnapshotLayout(store, rewritten);
    const beforeReplay = structuredClone(store.days);
    await submitSnapshot(store, rewritten);
    expect(store.days).toEqual(beforeReplay);
    rewritten.contributions.reverse();
    for (const day of rewritten.contributions) day.clients.reverse();
    await submitSnapshot(store, rewritten);
    expect(store.days).toEqual(beforeReplay);
    expectSnapshotLayout(store, rewritten);
  });

  it("allocates a lifetime deficit only to incomplete Droid days", async () => {
    const store = newStore();
    await submitSnapshot(store, originalSnapshot());
    const rewritten = snapshotBody([
      { date: "2026-08-07", costIsComplete: false, models: [
        { modelId: "unknown", tokens: 2, cost: 0, messages: 2 },
      ] },
      { date: "2026-08-08", costIsComplete: true, models: [
        { modelId: "gemini-3-pro", tokens: 100_000, cost: 60, messages: 2 },
      ] },
    ]);
    for (let replay = 0; replay < 3; replay++) {
      await submitSnapshot(store, rewritten);
      expectSnapshotLayout(store, rewritten);
      expect(storedCost(store)).toBe(100);
      const incomplete = store.days.find(({ date }) => date === "2026-08-07")!.sourceBreakdown.droid;
      const complete = store.days.find(({ date }) => date === "2026-08-08")!.sourceBreakdown.droid;
      expect(incomplete.cost).toBe(40);
      expect(incomplete.provenance?.costIsComplete).toBe(false);
      expect(complete.cost).toBe(60);
      expect(complete.models["gemini-3-pro"].cost).toBe(60);
      expect(complete.provenance?.costIsComplete).not.toBe(false);
    }
  });

  it("repairs previously retained model tokens and lets complete pricing correct inflated spend", async () => {
    const store = newStore();
    await submitSnapshot(store, originalSnapshot());
    // Model the already-persisted shape produced by the old day-floor merge.
    const oldCell = store.days[0].sourceBreakdown.droid;
    oldCell.models["moved-model"] = { ...oldCell.models["gemini-3-pro"], cost: 60 };
    oldCell.cost = 160;

    const incomplete = originalSnapshot();
    await submitSnapshot(store, incomplete);
    expectSnapshotLayout(store, incomplete);
    expect(storedCost(store)).toBe(160);
    const complete = originalSnapshot();
    complete.contributions[0].totals.costIsComplete = true;
    await submitSnapshot(store, complete);
    expectSnapshotLayout(store, complete);
    expect(storedCost(store)).toBe(100);
  });

  it("freezes an incomplete partial rescan after a replacement", async () => {
    const store = newStore();
    await submitSnapshot(store, originalSnapshot());
    await submitSnapshot(store, originalSnapshot());
    const beforePartial = structuredClone(store.days);
    const partial = snapshotBody([{
      date: "2026-08-09", costIsComplete: false,
      models: [{ modelId: "gemini-3-pro", tokens: 200_000, cost: 20, messages: 5 }],
    }]);
    partial.scanScope.fullHistory = false;
    await submitSnapshot(store, partial);
    expect(store.days).toEqual(beforePartial);
  });

  it("replaces stored Droid days when a full snapshot re-dates the same lifetime", async () => {
    const { store, firstJson, secondJson } = await submitOldThenNew("droid");

    expect(firstJson.metrics.totalTokens).toBe(240_000);
    expect(secondJson.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(store.days.map((day) => day.date).sort()).toEqual([
      "2026-08-07",
      "2026-08-08",
      "2026-08-09",
    ]);
    expect(store.days.find((day) => day.date === "2026-08-07")?.sourceBreakdown.droid.tokens).toBe(
      40_000,
    );
    expect(store.days.find((day) => day.date === "2026-08-08")?.sourceBreakdown.droid.tokens).toBe(
      120_000,
    );
    expect(store.days.find((day) => day.date === "2026-08-09")?.sourceBreakdown.droid.tokens).toBe(
      80_000,
    );
    expect(
      secondJson.warnings.some((warning: string) =>
        warning.includes("Established the Droid parser generation"),
      ),
    ).toBe(false);
    expect(
      secondJson.warnings.some((warning: string) =>
        warning.includes("Rewrote Droid daily layout"),
      ),
    ).toBe(true);
  });

  it("keeps the stored Droid cost floor when a full unpriced snapshot replaces the layout", async () => {
    const store = newStore();

    installTx(store);
    const priced = submissionBody("droid", SESSION_START_DATING);
    mockSubmit(priced);
    expect((await post(priced)).status).toBe(200);

    installTx(store);
    const unpriced = submissionBody("droid", PER_GENERATION_DATING);
    for (const day of unpriced.contributions) {
      day.clients[0].cost = 0;
      (day as { totals?: { costIsComplete: boolean } }).totals = {
        costIsComplete: false,
      };
    }
    mockSubmit(unpriced);
    const response = await post(unpriced);
    expect(response.status).toBe(200);

    const startDay = store.days.find((day) => day.date === "2026-08-07");
    expect(startDay?.sourceBreakdown.droid.tokens).toBe(40_000);
    expect(Number(startDay?.sourceBreakdown.droid.cost)).toBe(40);
    expect(storedCost(store)).toBe(240);
    expect(startDay?.sourceBreakdown.droid.provenance?.costIsComplete).toBe(
      false,
    );
  });

  it("carries the stored Droid cost onto new days when an unpriced snapshot moves every token", async () => {
    const store = newStore();

    installTx(store);
    const priced = submissionBody("droid", SESSION_START_DATING);
    mockSubmit(priced);
    expect((await post(priced)).status).toBe(200);

    installTx(store);
    const moved = submissionBody("droid", [
      { date: "2026-08-08", tokens: 120_000, messages: 6 },
      { date: "2026-08-09", tokens: 120_000, messages: 6 },
    ]);
    for (const day of moved.contributions) {
      day.clients[0].cost = 0;
      (day as { totals?: { costIsComplete: boolean } }).totals = {
        costIsComplete: false,
      };
    }
    mockSubmit(moved);
    const response = await post(moved);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(store.days.map((day) => day.date).sort()).toEqual([
      "2026-08-08",
      "2026-08-09",
    ]);
    expect(storedCost(store)).toBe(240);
    expect(json.metrics.dateRange.start).toBe("2026-08-08");
    expect(json.metrics.dateRange.end).toBe("2026-08-09");
  });

  it("still credits genuinely new Droid usage after the layout rewrite", async () => {
    const { store } = await submitOldThenNew("droid");

    installTx(store);
    const grown = submissionBody("droid", [
      ...PER_GENERATION_DATING,
      { date: "2026-08-10", tokens: 55_000, messages: 3 },
    ]);
    mockSubmit(grown);
    const response = await post(grown);
    expect(response.status).toBe(200);
    const json = await response.json();

    expect(json.metrics.totalTokens).toBe(295_000);
    expect(
      store.days.find((day) => day.date === "2026-08-10")?.sourceBreakdown.droid
        .tokens,
    ).toBe(55_000);
  });
});

describe("POST /api/submit goose ledger re-dating", () => {
  // Goose v1 dated a whole session on `sessions.created_at`; v2 dates each
  // recorded call by its usage-ledger timestamp. The first v2 submit from a
  // device that already stored the session must move those tokens, not add
  // them to the days the per-day merge guard keeps.
  function gooseBody(
    days: Array<{ date: string; tokens: number; messages: number }>,
    version: number,
  ) {
    const body = submissionBody("goose", days);
    return { ...body, scanScope: { ...body.scanScope, parserVersions: { goose: version } } };
  }

  async function submit(store: Store, body: ReturnType<typeof gooseBody>) {
    installTx(store);
    mockSubmit(body);
    const response = await post(body);
    expect(response.status).toBe(200);
    return response.json();
  }

  function gooseTokens(store: Store) {
    return Object.fromEntries(
      store.days
        .filter((day) => day.sourceBreakdown.goose)
        .map((day) => [day.date, day.sourceBreakdown.goose.tokens]),
    );
  }

  it("keeps the lifetime total when v2 splits a stored whole-session day", async () => {
    const store = newStore();
    await submit(store, gooseBody(SESSION_START_DATING, 1));
    expect(storedTokens(store)).toBe(240_000);

    const json = await submit(store, gooseBody(PER_GENERATION_DATING, 2));

    expect(json.metrics.totalTokens).toBe(240_000);
    expect(storedTokens(store)).toBe(240_000);
    expect(gooseTokens(store)).toEqual({
      "2026-08-07": 40_000,
      "2026-08-08": 120_000,
      "2026-08-09": 80_000,
    });
    expect(store.device.parserVersions.goose).toBe(2);
  });

  it("freezes a v1 resubmit after the device moved to v2", async () => {
    const store = newStore();
    await submit(store, gooseBody(SESSION_START_DATING, 1));
    await submit(store, gooseBody(PER_GENERATION_DATING, 2));
    const afterTransition = structuredClone(store.days);

    await submit(store, gooseBody(SESSION_START_DATING, 1));

    expect(store.days).toEqual(afterTransition);
    expect(storedTokens(store)).toBe(240_000);
  });
});

/**
 * A Droid day that also carries a client with no versioned parser. The
 * snapshot layout only ever moves the Droid cell, so the sibling's fate on a
 * day the snapshot no longer mentions is what the preserve warning describes.
 */
function droidAndClaudeBody(
  days: Array<{ date: string; droid?: number; claude?: number }>,
) {
  const dates = days.map((day) => day.date).sort();
  const entry = (client: string, tokens: number) => ({
    client,
    modelId: client === "droid" ? "gemini-3-pro" : "claude-sonnet-4",
    tokens: { input: tokens, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 },
    cost: tokens / 1000,
    messages: 2,
  });
  return {
    device: { id: "dev_1", name: "Device one" },
    meta: {
      generatedAt: "2026-08-10T00:00:00Z",
      version: "4.13.0",
      dateRange: { start: dates[0], end: dates[dates.length - 1] },
    },
    scanScope: { parserVersions: { droid: 1 }, fullHistory: true },
    summary: { clients: ["droid", "claude"] },
    years: [],
    contributions: days.map((day) => ({
      date: day.date,
      clients: [
        ...(day.droid ? [entry("droid", day.droid)] : []),
        ...(day.claude ? [entry("claude", day.claude)] : []),
      ],
    })),
  };
}

describe("POST /api/submit droid snapshot layout sibling clients", () => {
  it("does not floor complete Droid pricing because another client's day is incomplete", async () => {
    const store = newStore();
    const first = droidAndClaudeBody([
      { date: "2026-08-07", droid: 100_000 },
      { date: "2026-08-08", claude: 1_000 },
    ]);
    installTx(store);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    const corrected = droidAndClaudeBody([
      { date: "2026-08-07", droid: 100_000 },
      { date: "2026-08-08", claude: 1_000 },
    ]);
    corrected.contributions[0].clients[0].cost = 50;
    Object.assign(corrected.contributions[1], { totals: { costIsComplete: false } });
    installTx(store);
    mockSubmit(corrected);
    expect((await post(corrected)).status).toBe(200);
    const droid = store.days.find(({ date }) => date === "2026-08-07")!.sourceBreakdown.droid;
    expect(droid.cost).toBe(50);
    expect(droid.provenance?.costIsComplete).not.toBe(false);
    expect(store.days.find(({ date }) => date === "2026-08-08")!.sourceBreakdown.claude.cost).toBe(1);
  });

  it("does not report a sibling client as disappeared from a day the snapshot only emptied of Droid", async () => {
    const store = newStore();

    installTx(store);
    const first = droidAndClaudeBody([
      { date: "2026-08-07", droid: 240_000, claude: 10_000 },
    ]);
    mockSubmit(first);
    expect((await post(first)).status).toBe(200);

    installTx(store);
    const rewritten = droidAndClaudeBody([
      { date: "2026-08-08", droid: 120_000 },
      { date: "2026-08-09", droid: 120_000, claude: 10_000 },
    ]);
    mockSubmit(rewritten);
    const response = await post(rewritten);
    expect(response.status).toBe(200);
    const json = await response.json();

    // 08-07 is only in the write set because the Droid layout emptied it. The
    // day never disappeared for Claude -- the submission simply does not cover
    // it -- so the preserve warning must not fire.
    const startDay = store.days.find((day) => day.date === "2026-08-07");
    expect(startDay?.sourceBreakdown.claude?.tokens).toBe(10_000);
    expect(startDay?.sourceBreakdown.droid).toBeUndefined();
    expect(
      json.warnings.filter((warning: string) =>
        warning.includes("Preserved claude"),
      ),
    ).toEqual([]);
  });
});

describe("submission date range aggregate", () => {
  // This transaction double never enforces NOT NULL, so a green route test
  // proves nothing about a NULL date range. Pin the SQL expression instead:
  // `sql` is not mocked, so the fragment the route builds is a real drizzle
  // object and collectStrings reassembles it verbatim.
  function renderSql(fragment: unknown): string {
    const parts: string[] = [];
    collectStrings(fragment, parts);
    return parts.join("");
  }

  it("falls back to the unfiltered bounds, so a history with no token-bearing day is not NULL", async () => {
    const store = newStore();
    const { selectedColumns } = installTx(store);
    const body = submissionBody("droid", SESSION_START_DATING);
    mockSubmit(body);
    expect((await post(body)).status).toBe(200);

    const aggregate = selectedColumns.find(
      (columns) => "totalTokens" in columns && "dateStart" in columns,
    );
    expect(aggregate).toBeDefined();
    // MIN/MAX over the tokens filter alone is NULL for a user whose whole
    // stored history is legacy tokenless Cursor rows -- a shape validation
    // explicitly permits -- and both columns are NOT NULL.
    expect(renderSql(aggregate!.dateStart)).toBe(
      "COALESCE(MIN(CASE WHEN dailyBreakdown.tokens > 0 THEN dailyBreakdown.date END), MIN(dailyBreakdown.date))",
    );
    expect(renderSql(aggregate!.dateEnd)).toBe(
      "COALESCE(MAX(CASE WHEN dailyBreakdown.tokens > 0 THEN dailyBreakdown.date END), MAX(dailyBreakdown.date))",
    );
  });

  it("pins the NOT NULL columns the fallback exists for", () => {
    const migration = readFileSync(
      resolve(
        __dirname,
        "../../src/lib/db/migrations/0000_add_user_id_unique_constraint.sql",
      ),
      "utf8",
    );
    expect(migration).toContain('"date_start" date NOT NULL');
    expect(migration).toContain('"date_end" date NOT NULL');
  });
});

describe("POST /api/submit Antigravity family cost floors", () => {
  function familySnapshotBody(
    days: Array<{
      date: string;
      costIsComplete: boolean;
      models: Array<{ client: string; modelId: string; tokens: number; cost: number; messages: number }>;
    }>,
  ) {
    const body = submissionBody("antigravity", []);
    const dates = days.map(({ date }) => date).sort();
    const clients = [...new Set(days.flatMap((day) => day.models.map((model) => model.client)))];
    return {
      ...body,
      meta: { ...body.meta, dateRange: { start: dates[0], end: dates[dates.length - 1] } },
      summary: { clients },
      contributions: days.map((day) => ({
        date: day.date,
        totals: { costIsComplete: day.costIsComplete },
        clients: day.models.map((model) => ({
          client: model.client,
          modelId: model.modelId,
          tokens: { input: model.tokens, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 },
          cost: model.cost,
          messages: model.messages,
        })),
      })),
    };
  }

  async function submitFamily(store: Store, body: ReturnType<typeof familySnapshotBody>) {
    installTx(store);
    mockSubmit(body);
    const response = await post(body);
    expect(response.status).toBe(200);
    return response.json();
  }

  function declareRegisteredGeneration(body: ReturnType<typeof submissionBody>) {
    body.scanScope.parserVersions = Object.fromEntries(
      ANTIGRAVITY_FAMILY.map((client) => [
        client,
        SUPPORTED_VERSIONED_PARSERS[client],
      ]),
    );
  }

  it("credits Antigravity tokens when a full-family scan contains an unpriced model", async () => {
    const store = newStore();
    const unpricedSnapshot = (flashTokens: number) =>
      familySnapshotBody([
        {
          date: "2026-08-07",
          costIsComplete: false,
          models: [
            { client: "antigravity-cli", modelId: "gemini-3-pro", tokens: 1_000_000_000, cost: 0, messages: 5 },
            { client: "antigravity-extension", modelId: "gemini-3-flash", tokens: flashTokens, cost: 21, messages: 7 },
          ],
        },
      ]);

    const first = await submitFamily(store, unpricedSnapshot(2_100_000_000));
    expect(first.metrics.totalTokens).toBe(3_100_000_000);
    expect(storedTokens(store)).toBe(3_100_000_000);
    // The known partial cost is kept as-is; no price is invented for the
    // unpriced model.
    expect(storedCost(store)).toBeCloseTo(21, 8);
    // Incompleteness is visible on every stored family cell's provenance.
    expect(
      store.days.every((day) =>
        Object.values(day.sourceBreakdown).every(
          (cell) => cell.provenance?.costIsComplete === false,
        ),
      ),
    ).toBe(true);

    // An identical replay credits nothing again.
    await submitFamily(store, unpricedSnapshot(2_100_000_000));
    expect(storedTokens(store)).toBe(3_100_000_000);
    expect(storedCost(store)).toBeCloseTo(21, 8);

    // Growth on a later full-history snapshot that still contains the
    // unpriced history must not stay frozen.
    await submitFamily(store, unpricedSnapshot(2_200_000_000));
    expect(storedTokens(store)).toBe(3_200_000_000);
  });

  it("preserves the Antigravity family cost floor when unpriced usage moves source and date", async () => {
    const store = newStore();
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-07", costIsComplete: true, models: [
        { client: "antigravity", modelId: "gemini-3-pro", tokens: 100, cost: 10, messages: 2 },
      ] },
    ]));
    expect(storedCost(store)).toBeCloseTo(10, 8);

    // The same usage moves to the IDE extension on a new date, unpriced.
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-08", costIsComplete: false, models: [
        { client: "antigravity-extension", modelId: "gemini-3-pro", tokens: 100, cost: 0, messages: 2 },
      ] },
    ]));
    expect(storedTokens(store)).toBe(100);
    expect(store.days).toHaveLength(1);
    expect(store.days[0].date).toBe("2026-08-08");
    // The credited lifetime spend survived the source move.
    expect(storedCost(store)).toBeCloseTo(10, 8);
    expect(
      store.days[0].sourceBreakdown["antigravity-extension"]?.provenance
        ?.costIsComplete,
    ).toBe(false);

    // Replay: the floor is restored once, not compounded.
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-08", costIsComplete: false, models: [
        { client: "antigravity-extension", modelId: "gemini-3-pro", tokens: 100, cost: 0, messages: 2 },
      ] },
    ]));
    expect(storedCost(store)).toBeCloseTo(10, 8);
  });

  it("floors the family lifetime once: known per-model spend is not stacked", async () => {
    const store = newStore();
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-07", costIsComplete: true, models: [
        { client: "antigravity", modelId: "gemini-3-pro", tokens: 100, cost: 10, messages: 2 },
      ] },
    ]));

    // The replacement reports the old model unpriced (incomplete, $0) plus a
    // newly priced model at $5. The family floor is a LIFETIME scalar, not a
    // per-model preservation: the known total $10 stands, the $5 counts
    // toward it, and the $5 deficit lands on the incomplete cell. Per-model
    // floors would stack to $15.
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-08", costIsComplete: false, models: [
        { client: "antigravity-cli", modelId: "gemini-3-pro", tokens: 60, cost: 0, messages: 1 },
      ] },
      { date: "2026-08-09", costIsComplete: true, models: [
        { client: "antigravity-extension", modelId: "gemini-3-pro", tokens: 40, cost: 5, messages: 1 },
      ] },
    ]));
    expect(storedTokens(store)).toBe(100);
    expect(storedCost(store)).toBeCloseTo(10, 8);
    const cliDay = store.days.find((day) => day.sourceBreakdown["antigravity-cli"])!;
    expect(cliDay.sourceBreakdown["antigravity-cli"]!.cost).toBeCloseTo(5, 8);
    const extensionDay = store.days.find((day) => day.sourceBreakdown["antigravity-extension"])!;
    expect(extensionDay.sourceBreakdown["antigravity-extension"]!.cost).toBeCloseTo(5, 8);
  });

  it("keeps complete Antigravity cells exact while flooring only incomplete cells", async () => {
    const store = newStore();
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-07", costIsComplete: true, models: [
        { client: "antigravity", modelId: "gemini-3-pro", tokens: 100, cost: 10, messages: 2 },
      ] },
    ]));

    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-07", costIsComplete: true, models: [
        { client: "antigravity-extension", modelId: "gemini-3-pro", tokens: 60, cost: 7, messages: 1 },
      ] },
      { date: "2026-08-08", costIsComplete: false, models: [
        { client: "antigravity-cli", modelId: "gemini-3-pro", tokens: 40, cost: 0, messages: 1 },
      ] },
    ]));

    const complete = store.days.find((day) => day.date === "2026-08-07")!;
    const incomplete = store.days.find((day) => day.date === "2026-08-08")!;
    expect(complete.sourceBreakdown["antigravity-extension"]!.cost).toBeCloseTo(7, 8);
    // The $3 deficit lands on the incomplete cell only.
    expect(incomplete.sourceBreakdown["antigravity-cli"]!.cost).toBeCloseTo(3, 8);
    expect(storedCost(store)).toBeCloseTo(10, 8);
  });

  it("clears the Antigravity cost floor when full pricing recovers", async () => {
    const store = newStore();
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-07", costIsComplete: true, models: [
        { client: "antigravity", modelId: "gemini-3-pro", tokens: 100, cost: 10, messages: 2 },
      ] },
    ]));
    await submitFamily(store, familySnapshotBody([
      { date: "2026-08-08", costIsComplete: false, models: [
        { client: "antigravity-extension", modelId: "gemini-3-pro", tokens: 100, cost: 0, messages: 2 },
      ] },
    ]));
    expect(storedCost(store)).toBeCloseTo(10, 8);

    // A fully priced snapshot of the same coverage replaces exactly,
    // including downward, and clears the incompleteness.
    const recovered = await submitFamily(store, familySnapshotBody([
      { date: "2026-08-09", costIsComplete: true, models: [
        { client: "antigravity-extension", modelId: "gemini-3-pro", tokens: 100, cost: 6, messages: 2 },
      ] },
    ]));
    expect(recovered.metrics.totalCost).toBeCloseTo(6, 8);
    expect(storedCost(store)).toBeCloseTo(6, 8);
    expect(storedTokens(store)).toBe(100);
    expect(
      store.days.every((day) =>
        Object.values(day.sourceBreakdown).every(
          (cell) => cell.provenance?.costIsComplete !== false,
        ),
      ),
    ).toBe(true);
  });

  it("reconciles and credits new usage when legacy gemini-default, unknown, or thinking model IDs are resolved on rescan", async () => {
    const store = newStore();
    await submitFamily(store, familySnapshotBody([
      {
        date: "2026-07-18",
        costIsComplete: true,
        models: [
          { client: "antigravity-cli", modelId: "gemini-default", tokens: 70_000_000, cost: 10, messages: 400 },
        ],
      },
      {
        date: "2026-08-27",
        costIsComplete: false,
        models: [
          { client: "antigravity-cli", modelId: "unknown", tokens: 3_000, cost: 0, messages: 3 },
          { client: "antigravity-cli", modelId: "claude-opus-4-6-thinking", tokens: 50_000, cost: 2, messages: 10 },
        ],
      },
    ]));
    expect(storedTokens(store)).toBe(70_053_000);

    const upgraded = await submitFamily(store, familySnapshotBody([
      {
        date: "2026-07-18",
        costIsComplete: true,
        models: [
          { client: "antigravity-cli", modelId: "gemini-3.5-flash-extra-low", tokens: 30_000_000, cost: 4, messages: 180 },
          { client: "antigravity-cli", modelId: "gemini-3.5-flash-medium", tokens: 40_000_000, cost: 6, messages: 220 },
        ],
      },
      {
        date: "2026-08-27",
        costIsComplete: true,
        models: [
          { client: "antigravity-cli", modelId: "gemini-3.7-flash", tokens: 3_000, cost: 0.05, messages: 3 },
          { client: "antigravity-cli", modelId: "claude-opus-4-6", tokens: 50_000, cost: 2, messages: 10 },
        ],
      },
      {
        date: "2026-10-18",
        costIsComplete: true,
        models: [
          { client: "antigravity-cli", modelId: "gemini-4-argon-trial", tokens: 27_110_137, cost: 5.71, messages: 177 },
        ],
      },
    ]));

    expect(upgraded.metrics.totalTokens).toBe(97_163_137);
    expect(upgraded.metrics.totalCost).toBeCloseTo(17.76, 8);
    expect(storedTokens(store)).toBe(97_163_137);
    expect(storedCost(store)).toBeCloseTo(17.76, 8);
    expect(
      (upgraded.warnings ?? []).some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(false);
    const day0718 = store.days.find((day) => day.date === "2026-07-18")!;
    expect(
      day0718.sourceBreakdown["antigravity-cli"]!.models["gemini-default"],
    ).toBeUndefined();
    expect(
      day0718.sourceBreakdown["antigravity-cli"]!.models[
        "gemini-3.5-flash-extra-low"
      ]!.tokens,
    ).toBe(30_000_000);
    expect(
      day0718.sourceBreakdown["antigravity-cli"]!.models[
        "gemini-3.5-flash-medium"
      ]!.tokens,
    ).toBe(40_000_000);
    const day1018 = store.days.find((day) => day.date === "2026-10-18")!;
    expect(
      day1018.sourceBreakdown["antigravity-cli"]!.models[
        "gemini-4-argon-trial"
      ]!.tokens,
    ).toBe(27_110_137);
  });

  it("reconciles v1->v2 Antigravity recount proofs (removing #1 model enum inflation, unswapping #9/#10 output/reasoning, adding #4 cacheWrite, and dropping 0-token phantom turns)", async () => {
    const store = newStore();

    // Step 1: Device submits under the old v1 parser where:
    // - #1 = 1132 was added to #2 = 500 -> input = 1632
    // - #9 = 40 (thinking) was mapped to output, #10 = 300 (response) was mapped to reasoning
    // - #4 = 125 (cacheWrite) was ignored (0)
    // - A failed 0-token generation carrying only #1 = 1026 was emitted as an `unknown` message
    const v1Body = submissionBody("antigravity-cli", []);
    v1Body.meta.dateRange = { start: "2026-08-10", end: "2026-08-10" };
    v1Body.summary = { clients: ["antigravity-cli"] };
    (v1Body as any).contributions = [
      {
        date: "2026-08-10",
        totals: {
          tokens: 1632 + 40 + 16000 + 300 + 1026,
          cost: 1.5,
          messages: 2,
          costIsComplete: false,
        },
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-high",
            tokens: {
              input: 1632,
              output: 40,
              cacheRead: 16000,
              cacheWrite: 0,
              reasoning: 300,
            },
            cost: 1.5,
            messages: 1,
          },
          {
            client: "antigravity-cli",
            modelId: "unknown",
            tokens: {
              input: 1026,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 0,
            messages: 1,
          },
        ],
      },
    ];
    await submitFamily(store, v1Body as any);
    expect(storedTokens(store)).toBe(18_998);
    for (const client of ANTIGRAVITY_FAMILY) {
      expect(store.device.parserVersions[client]).toBe(1);
    }

    // Step 2: Device upgrades to the v2 parser and submits with scanScope.recountProofs:
    // - input is 500, output is 300, reasoning is 40, cacheWrite is 125, cacheRead is 16000
    // - the 0-token `unknown` phantom turn is dropped (corrected = 0)
    const v2Body = submissionBody("antigravity-cli", []);
    declareRegisteredGeneration(v2Body);
    v2Body.meta.dateRange = { start: "2026-08-10", end: "2026-08-10" };
    v2Body.summary = { clients: ["antigravity-cli"] };
    (v2Body as any).contributions = [
      {
        date: "2026-08-10",
        totals: {
          tokens: 500 + 300 + 16000 + 125 + 40,
          cost: 1.2,
          messages: 1,
          costIsComplete: true,
        },
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-high",
            tokens: {
              input: 500,
              output: 300,
              cacheRead: 16000,
              cacheWrite: 125,
              reasoning: 40,
            },
            cost: 1.2,
            messages: 1,
          },
        ],
      },
    ];
    (v2Body.scanScope as Record<string, unknown>).recountProofs = {
      "antigravity-cli": {
        "2026-08-10": {
          "gemini-3.5-flash-high": {
            previous: {
              tokens: {
                input: 1632,
                output: 40,
                cacheRead: 16000,
                cacheWrite: 0,
                reasoning: 300,
              },
              cost: 1.5,
              messages: 1,
            },
            corrected: {
              tokens: {
                input: 500,
                output: 300,
                cacheRead: 16000,
                cacheWrite: 125,
                reasoning: 40,
              },
              cost: 1.2,
              messages: 1,
            },
          },
          unknown: {
            previous: {
              tokens: {
                input: 1026,
                output: 0,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
              },
              cost: 0,
              messages: 1,
            },
            corrected: {
              tokens: {
                input: 0,
                output: 0,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
              },
              cost: 0,
              messages: 0,
            },
          },
        },
      },
    };

    const upgraded = await submitFamily(
      store,
      v2Body as ReturnType<typeof familySnapshotBody>,
    );
    expect(
      (upgraded.warnings ?? []).some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(false);
    expect(storedTokens(store)).toBe(16_965);
    expect(storedCost(store)).toBeCloseTo(1.2, 8);
    for (const client of ANTIGRAVITY_FAMILY) {
      expect(store.device.parserVersions[client]).toBe(2);
    }
    const cell = store.days[0]!.sourceBreakdown["antigravity-cli"]!;
    expect(cell.input).toBe(500);
    expect(cell.output).toBe(300);
    expect(cell.cacheRead).toBe(16000);
    expect(cell.cacheWrite).toBe(125);
    expect(cell.reasoning).toBe(40);
    expect(cell.messages).toBe(1);
    expect(cell.models["unknown"]).toBeUndefined();

    // Step 3: Deleting local history after transitioning to v2 still freezes!
    const shrunkBody = submissionBody("antigravity-cli", []);
    declareRegisteredGeneration(shrunkBody);
    shrunkBody.meta.dateRange = { start: "2026-08-10", end: "2026-08-10" };
    shrunkBody.summary = { clients: ["antigravity-cli"] };
    (shrunkBody as any).contributions = [
      {
        date: "2026-08-10",
        totals: {
          tokens: 100 + 50,
          cost: 0.2,
          messages: 1,
          costIsComplete: true,
        },
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-high",
            tokens: {
              input: 100,
              output: 50,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 0.2,
            messages: 1,
          },
        ],
      },
    ];
    const shrunk = await submitFamily(
      store,
      shrunkBody as any,
    );
    expect(
      (shrunk.warnings ?? []).some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
    expect(storedTokens(store)).toBe(16_965);

    // Step 4: A subsequent post-v2 submission cannot attach recount proofs to lower stored v2 history
    const maliciousPostV2Body = submissionBody("antigravity-cli", []);
    declareRegisteredGeneration(maliciousPostV2Body);
    maliciousPostV2Body.meta.dateRange = { start: "2026-08-10", end: "2026-08-10" };
    maliciousPostV2Body.summary = { clients: ["antigravity-cli"] };
    (maliciousPostV2Body as any).contributions = [
      {
        date: "2026-08-10",
        totals: {
          tokens: 500,
          cost: 0.1,
          messages: 1,
          costIsComplete: true,
        },
        clients: [
          {
            client: "antigravity-cli",
            modelId: "gemini-3.5-flash-high",
            tokens: {
              input: 500,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              reasoning: 0,
            },
            cost: 0.1,
            messages: 1,
          },
        ],
      },
    ];
    (maliciousPostV2Body.scanScope as Record<string, unknown>).recountProofs = {
      "antigravity-cli": {
        "2026-08-10": {
          "gemini-3.5-flash-high": {
            previous: {
              tokens: {
                input: 500,
                output: 300,
                cacheRead: 16000,
                cacheWrite: 125,
                reasoning: 40,
              },
              cost: 1000.0, // Malicious claim to wipe cost floor
              messages: 1,
            },
            corrected: {
              tokens: {
                input: 500,
                output: 0,
                cacheRead: 0,
                cacheWrite: 0,
                reasoning: 0,
              },
              cost: 0.1,
              messages: 1,
            },
          },
        },
      },
    };
    const postV2Result = await submitFamily(store, maliciousPostV2Body as any);
    expect(
      (postV2Result.warnings ?? []).some((warning: string) =>
        warning.includes("Preserved Antigravity sources together"),
      ),
    ).toBe(true);
    expect(storedTokens(store)).toBe(16_965);
    expect(storedCost(store)).toBeCloseTo(1.2, 8);
  });

  it("keeps a device on generation 2 from being rolled back by an older CLI or lowered by a later proof", async () => {
    const DATE = "2026-08-10";
    const MODEL = "gemini-3.5-flash-high";
    type Count = {
      tokens: { input: number; output: number; cacheRead: number; cacheWrite: number; reasoning: number };
      cost: number;
      messages: number;
    };
    // No cache write, so a forged proof whose previous side equals the stored
    // generation-2 cell still passes every structural check.
    const generation1: Count = {
      tokens: { input: 1632, output: 40, cacheRead: 16000, cacheWrite: 0, reasoning: 300 },
      cost: 1.5,
      messages: 1,
    };
    const generation2: Count = {
      tokens: { input: 500, output: 300, cacheRead: 16000, cacheWrite: 0, reasoning: 40 },
      cost: 1.2,
      messages: 1,
    };
    const lowered: Count = {
      tokens: { input: 100, output: 300, cacheRead: 16000, cacheWrite: 0, reasoning: 40 },
      cost: 0.1,
      messages: 1,
    };
    const total = (count: Count) =>
      Object.values(count.tokens).reduce((sum, n) => sum + n, 0);
    const body = (
      count: Count,
      options: { registered: boolean; proofFrom?: Count },
    ) => {
      const built = submissionBody("antigravity-cli", []);
      if (options.registered) declareRegisteredGeneration(built);
      built.meta.dateRange = { start: DATE, end: DATE };
      built.summary = { clients: ["antigravity-cli"] };
      (built as any).contributions = [
        {
          date: DATE,
          totals: { costIsComplete: true },
          clients: [{ client: "antigravity-cli", modelId: MODEL, ...count }],
        },
      ];
      if (options.proofFrom) {
        (built.scanScope as Record<string, unknown>).recountProofs = {
          "antigravity-cli": {
            [DATE]: { [MODEL]: { previous: options.proofFrom, corrected: count } },
          },
        };
      }
      return built as ReturnType<typeof familySnapshotBody>;
    };
    const preserved = (json: { warnings?: string[] }) =>
      (json.warnings ?? []).find((warning) =>
        warning.includes("Preserved Antigravity sources together"),
      );
    const store = newStore();

    await submitFamily(store, body(generation1, { registered: false }));
    expect(storedTokens(store)).toBe(total(generation1));

    const upgraded = await submitFamily(
      store,
      body(generation2, { registered: true, proofFrom: generation1 }),
    );
    expect(preserved(upgraded)).toBeUndefined();
    expect(storedTokens(store)).toBe(total(generation2));
    expect(storedCost(store)).toBeCloseTo(1.2, 8);

    // An older CLI on the same device still counts the model enum as input.
    const rolledBack = await submitFamily(
      store,
      body(generation1, { registered: false }),
    );
    expect(preserved(rolledBack)).toContain("Update the Tokscale CLI");
    expect(storedTokens(store)).toBe(total(generation2));
    expect(storedCost(store)).toBeCloseTo(1.2, 8);

    const forged = await submitFamily(
      store,
      body(lowered, { registered: true, proofFrom: generation2 }),
    );
    expect(preserved(forged)).toBeDefined();
    expect(storedTokens(store)).toBe(total(generation2));
    expect(storedCost(store)).toBeCloseTo(1.2, 8);
    for (const client of ANTIGRAVITY_FAMILY) {
      expect(store.device.parserVersions[client]).toBe(2);
    }
  });
});
