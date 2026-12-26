import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const mockState = vi.hoisted(() => {
  const getSessionFromRequest = vi.fn();
  const advanceExploreCacheRevision = vi.fn(async () => {});
  const invalidateHiddenUsageCaches = vi.fn(async () => {});
  const getSubmittedUsageEntries = vi.fn(async () => ({ clients: [], models: [] }));
  const updates: unknown[] = [];
  let storedHiddenUsage: unknown = null;
  let submittedNames: string[] | null = null;
  let userExists = true;

  function selectBuilder() {
    const builder = {
      from: vi.fn(() => builder),
      leftJoin: vi.fn(() => builder),
      where: vi.fn(() => builder),
      for: vi.fn(() => builder),
      limit: vi.fn(async () =>
        userExists ? [{ username: "Alice", hiddenUsage: storedHiddenUsage, mcpServers: submittedNames }] : [],
      ),
    };
    return builder;
  }

  const db = {
    select: vi.fn(() => selectBuilder()),
    update: vi.fn(() => ({
      set: vi.fn((values: { hiddenUsage: unknown }) => ({
        where: vi.fn(async () => {
          updates.push(values);
          storedHiddenUsage = values.hiddenUsage;
        }),
      })),
    })),
    transaction: vi.fn(async (callback: (tx: unknown) => Promise<unknown>) => callback(db)),
  };

  return {
    getSessionFromRequest,
    advanceExploreCacheRevision,
    invalidateHiddenUsageCaches,
    getSubmittedUsageEntries,
    db,
    updates,
    reset() {
      getSessionFromRequest.mockReset();
      getSessionFromRequest.mockResolvedValue({ id: "user-1", username: "Alice" });
      advanceExploreCacheRevision.mockClear();
      invalidateHiddenUsageCaches.mockClear();
      getSubmittedUsageEntries.mockClear();
      db.update.mockClear();
      updates.length = 0;
      storedHiddenUsage = null;
      submittedNames = null;
      userExists = true;
    },
    setSubmittedNames(names: string[]) {
      submittedNames = names;
    },
    setStored(value: unknown) {
      storedHiddenUsage = value;
    },
    setUserExists(value: boolean) {
      userExists = value;
    },
  };
});

vi.mock("drizzle-orm", () => ({ eq: vi.fn(() => "eq") }));
vi.mock("@/lib/db", () => ({
  db: mockState.db,
  submissions: { userId: "submissions.userId", mcpServers: "submissions.mcpServers" },
  users: { id: "users.id", username: "users.username", hiddenUsage: "users.hiddenUsage" },
}));
vi.mock("@/lib/auth/requestSession", () => ({
  getSessionFromRequest: mockState.getSessionFromRequest,
}));
vi.mock("@/lib/explore/revision", () => ({
  advanceExploreCacheRevision: mockState.advanceExploreCacheRevision,
}));
vi.mock("@/lib/hiddenUsage/cache", () => ({
  invalidateHiddenUsageCaches: mockState.invalidateHiddenUsageCaches,
}));
vi.mock("@/lib/hiddenUsage/entries", () => ({
  getSubmittedUsageEntries: mockState.getSubmittedUsageEntries,
}));

type RouteModule = typeof import("../../src/app/api/settings/hidden-usage/route");
let GET: RouteModule["GET"];
let PUT: RouteModule["PUT"];

beforeAll(async () => {
  ({ GET, PUT } = await import("../../src/app/api/settings/hidden-usage/route"));
});

beforeEach(() => {
  mockState.reset();
});

function putRequest(body: unknown): Request {
  return new Request("http://localhost:3000/api/settings/hidden-usage", {
    method: "PUT",
    headers: { "Content-Type": "application/json", Origin: "http://localhost:3000" },
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
}

describe("GET /api/settings/hidden-usage", () => {
  it("requires a session", async () => {
    mockState.getSessionFromRequest.mockResolvedValue(null);
    const response = await GET(new Request("http://localhost:3000/api/settings/hidden-usage"));
    expect(response.status).toBe(401);
  });

  it("returns the stored list and the owner's submitted entries", async () => {
    mockState.setStored({ clients: ["lmstudio"], models: ["qwen"], mcp: { hideAll: true, hidden: ["team"] } });
    mockState.setSubmittedNames(["Team", "team", " Other "]);
    mockState.getSubmittedUsageEntries.mockResolvedValueOnce({
      clients: [{ key: "lmstudio", tokens: 10, cost: 0 }],
      models: [],
    } as never);

    const response = await GET(new Request("http://localhost:3000/api/settings/hidden-usage"));

    expect(response.status).toBe(200);
    expect(response.headers.get("Cache-Control")).toBe("private, no-store");
    expect(mockState.getSessionFromRequest).toHaveBeenCalledWith(expect.anything(), { allowAuthorizationHeader: false });
    expect(await response.json()).toEqual({
      revision: expect.any(String),
      mcp: { names: ["Team", "Other"], hideAll: true, hidden: ["team"] },
      hidden: { clients: ["lmstudio"], models: ["qwen"] },
      entries: { clients: [{ key: "lmstudio", tokens: 10, cost: 0 }], models: [] },
    });
    expect(mockState.getSubmittedUsageEntries).toHaveBeenCalledWith("user-1");
  });

  it("reports an empty list when nothing is hidden", async () => {
    const response = await GET(new Request("http://localhost:3000/api/settings/hidden-usage"));
    expect(await response.json()).toMatchObject({
      hidden: { clients: [], models: [] },
      mcp: { names: [], hideAll: false, hidden: [] },
    });
  });
});

describe("PUT /api/settings/hidden-usage", () => {
  it("requires a session", async () => {
    mockState.getSessionFromRequest.mockResolvedValue(null);
    const response = await PUT(putRequest({ clients: [], models: [] }));
    expect(response.status).toBe(401);
    expect(mockState.db.update).not.toHaveBeenCalled();
  });

  it.each([
    ["malformed JSON", "{"],
    ["missing lists", {}],
    ["a non-string entry", { clients: [1], models: [] }],
    ["an empty entry", { clients: ["  "], models: [] }],
    ["an entry with control characters", { clients: [], models: ["a\u0000b"] }],
    ["an entry over 256 characters", { clients: [], models: ["m".repeat(257)] }],
    ["more than 200 entries", { clients: [], models: Array.from({ length: 201 }, (_, i) => `m${i}`) }],
    ["unknown keys", { clients: [], models: [], devices: [] }],
    ["invalid MCP switch", { clients: [], models: [], mcp: { hideAll: "false", hidden: [] } }],
    ["missing MCP list", { clients: [], models: [], mcp: { hideAll: true } }],
    ["unsafe name", { clients: [], models: [], mcp: { hideAll: false, hidden: ["a\u0000b"] } }],
    ["submitting names via settings", { clients: [], models: [], mcp: { hideAll: false, hidden: [], names: [] } }],
  ])("rejects %s", async (_label, body) => {
    const response = await PUT(putRequest(body));
    expect(response.status).toBe(400);
    expect(mockState.db.update).not.toHaveBeenCalled();
    expect(mockState.advanceExploreCacheRevision).not.toHaveBeenCalled();
  });

  it("stores the normalized list, advances the explore revision and refreshes caches", async () => {
    const response = await PUT(
      putRequest({ clients: [" LMStudio ", "kilocode", "lmstudio"], models: ["qwen-mlx", " qwen-mlx", "Gemma"] }),
    );

    expect(response.status).toBe(200);
    const expected = { clients: ["kilo", "lmstudio"], models: ["Gemma", "qwen-mlx"] };
    expect(await response.json()).toEqual({ success: true, revision: expect.any(String), hidden: expected, mcp: { hideAll: false, hidden: [] } });
    expect(mockState.updates).toEqual([{ hiddenUsage: expected }]);
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledTimes(1);
    expect(mockState.invalidateHiddenUsageCaches).toHaveBeenCalledWith({ id: "user-1", username: "Alice", profileOnly: false });
  });

  it("stores NULL when the list is emptied", async () => {
    mockState.setStored({ clients: ["lmstudio"], models: [] });

    const response = await PUT(putRequest({ clients: [], models: [] }));

    expect(await response.json()).toEqual({ success: true, revision: expect.any(String), hidden: { clients: [], models: [] }, mcp: { hideAll: false, hidden: [] } });
    expect(mockState.updates).toEqual([{ hiddenUsage: null }]);
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledTimes(1);
  });

  it("keeps MCP choices across a legacy save without invalidating shared stats for MCP-only changes", async () => {
    const empty = { clients: [], models: [] };
    const mcp = { hideAll: true, hidden: ["private"] };
    const loaded = await GET(new Request("http://localhost:3000/api/settings/hidden-usage"));
    const { revision } = await loaded.json();
    const saved = await PUT(putRequest({ ...empty, revision, mcp: { hideAll: true, hidden: [" Private ", "PRIVATE"] } }));
    const first = await saved.json();
    expect(first).toEqual({ success: true, revision: expect.any(String), hidden: empty, mcp });
    expect(first.revision).not.toBe(revision);
    expect(mockState.updates).toEqual([{ hiddenUsage: { ...empty, mcp } }]);
    expect(mockState.advanceExploreCacheRevision).not.toHaveBeenCalled();
    expect(mockState.invalidateHiddenUsageCaches).toHaveBeenCalledWith({
      id: "user-1", username: "Alice", profileOnly: true,
    });

    await PUT(putRequest({ ...empty, mcp, revision: first.revision }));
    expect(mockState.updates).toHaveLength(1);
    const oldClientSave = await PUT(putRequest({ clients: ["codex"], models: [] }));
    const current = await oldClientSave.json();
    expect(current.mcp).toEqual(mcp);
    expect(mockState.updates.at(-1)).toEqual({ hiddenUsage: { clients: ["codex"], models: [], mcp } });
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledTimes(1);

    await PUT(putRequest({ ...empty, revision: current.revision, mcp: { hideAll: false, hidden: [] } }));
    expect(mockState.updates.at(-1)).toEqual({ hiddenUsage: null });
  });

  it("rejects stale tabs and unversioned MCP writes instead of making hidden names public", async () => {
    const loaded = await GET(new Request("http://localhost:3000/api/settings/hidden-usage"));
    const { revision } = await loaded.json();
    const initial = { clients: [], models: [] };
    const mcp = { hideAll: false, hidden: ["one"] };
    mockState.setStored({ ...initial, models: ["private"], mcp: { hideAll: true, hidden: [] } });
    for (const body of [{ ...initial, mcp, revision }, { ...initial, revision }, { ...initial, mcp }]) {
      const response = await PUT(putRequest(body));
      expect(response.status).toBe(409);
    }
    expect(mockState.updates).toEqual([]);
    expect(mockState.invalidateHiddenUsageCaches).not.toHaveBeenCalled();
  });

  it("skips the write and cache refresh when nothing changed", async () => {
    mockState.setStored({ clients: ["lmstudio"], models: [] });

    const response = await PUT(putRequest({ clients: ["LMSTUDIO"], models: [] }));

    expect(response.status).toBe(200);
    expect(mockState.db.update).not.toHaveBeenCalled();
    expect(mockState.advanceExploreCacheRevision).not.toHaveBeenCalled();
    expect(mockState.invalidateHiddenUsageCaches).not.toHaveBeenCalled();
  });

  it("returns 404 when the session user no longer exists", async () => {
    mockState.setUserExists(false);
    const response = await PUT(putRequest({ clients: ["lmstudio"], models: [] }));
    expect(response.status).toBe(404);
  });
});
