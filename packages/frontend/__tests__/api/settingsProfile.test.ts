import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const mockState = vi.hoisted(() => {
  const getSession = vi.fn();
  const getSessionFromHeader = vi.fn();
  const invalidateUserIdentityCaches = vi.fn(async () => undefined);
  const advanceExploreCacheRevision = vi.fn(async () => {});
  const eq = vi.fn((left: unknown, right: unknown) => ({ op: "eq", left, right }));
  let storedDisplayName: string | null;
  const lock = vi.fn(async () =>
    updatedRows.length ? [{ displayName: storedDisplayName }] : [],
  );
  const returning = vi.fn(async () => {
    storedDisplayName = updatedRows[0]?.displayName ?? null;
    return updatedRows;
  });
  const where = vi.fn(() => ({ returning }));
  const set = vi.fn((values: Record<string, unknown>) => {
    lastSetValues = values;
    return { where };
  });
  const update = vi.fn(() => ({ set }));
  const tx = {
    select: () => ({ from: () => ({ where: () => ({ for: lock }) }) }),
    update,
  };
  const transaction = vi.fn((callback: (tx: unknown) => Promise<unknown>) => callback(tx));

  let updatedRows: Array<{
    id: string;
    username: string;
    displayName: string | null;
    displayNameCustom: boolean;
    avatarUrl: string | null;
    email: string | null;
  }> = [];
  let lastSetValues: Record<string, unknown> | null = null;

  const users = {
    id: "users.id",
    username: "users.username",
    displayName: "users.displayName",
    displayNameCustom: "users.displayNameCustom",
    avatarUrl: "users.avatarUrl",
    email: "users.email",
    updatedAt: "users.updatedAt",
  };

  return {
    getSession,
    getSessionFromHeader,
    invalidateUserIdentityCaches,
    eq,
    db: { transaction },
    tx,
    lock,
    advanceExploreCacheRevision,
    users,
    setUpdatedRows(rows: typeof updatedRows, currentName: string | null = "Alice GitHub") {
      updatedRows = rows;
      storedDisplayName = currentName;
    },
    getLastSetValues() {
      return lastSetValues;
    },
    reset() {
      getSession.mockReset();
      getSessionFromHeader.mockReset();
      invalidateUserIdentityCaches.mockClear();
      advanceExploreCacheRevision.mockReset();
      transaction.mockClear();
      lock.mockClear();
      eq.mockClear();
      returning.mockClear();
      where.mockClear();
      set.mockClear();
      update.mockClear();
      updatedRows = [];
      lastSetValues = null;
    },
  };
});

vi.mock("drizzle-orm", () => ({
  eq: mockState.eq,
}));

vi.mock("@/lib/auth/session", () => ({
  getSession: mockState.getSession,
  getSessionFromHeader: mockState.getSessionFromHeader,
}));

vi.mock("@/lib/auth/syncGitHubUser", () => ({
  invalidateUserIdentityCaches: mockState.invalidateUserIdentityCaches,
}));

vi.mock("@/lib/explore/revision", () => ({
  advanceExploreCacheRevision: mockState.advanceExploreCacheRevision,
}));

vi.mock("@/lib/db", () => ({
  db: mockState.db,
  users: mockState.users,
}));

type RouteExports = typeof import("../../src/app/api/settings/profile/route");

let PATCH: RouteExports["PATCH"];

beforeAll(async () => {
  const route = await import("../../src/app/api/settings/profile/route");
  PATCH = route.PATCH;
});

beforeEach(() => {
  mockState.reset();
});

function session() {
  return {
    id: "user-1",
    username: "Alice",
    displayName: "Alice GitHub",
    displayNameCustom: false,
    avatarUrl: "https://avatars.githubusercontent.com/u/1?v=4",
    githubId: 1,
  };
}

function createRequest(
  body: unknown,
  headers: Record<string, string> = { Origin: "http://localhost:3000" },
) {
  return new Request("http://localhost:3000/api/settings/profile", {
    method: "PATCH",
    headers,
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
}

describe("PATCH /api/settings/profile", () => {
  it("returns 401 for cookie auth when Origin is missing", async () => {
    mockState.getSession.mockResolvedValue(session());

    const response = await PATCH(createRequest({ displayName: "Custom" }, {}));

    expect(response.status).toBe(401);
    expect(await response.json()).toEqual({ error: "Not authenticated" });
    expect(mockState.getSession).not.toHaveBeenCalled();
    expect(mockState.db.transaction).not.toHaveBeenCalled();
  });

  it("returns 401 for cookie auth when Origin is not allowed", async () => {
    mockState.getSession.mockResolvedValue(session());

    const response = await PATCH(
      createRequest(
        { displayName: "Custom" },
        { Origin: "https://attacker.example" },
      ),
    );

    expect(response.status).toBe(401);
    expect(await response.json()).toEqual({ error: "Not authenticated" });
    expect(mockState.getSession).not.toHaveBeenCalled();
    expect(mockState.db.transaction).not.toHaveBeenCalled();
  });

  it("returns 401 when unauthenticated", async () => {
    mockState.getSession.mockResolvedValue(null);

    const response = await PATCH(createRequest({ displayName: "Custom" }));

    expect(response.status).toBe(401);
    expect(await response.json()).toEqual({ error: "Not authenticated" });
    expect(mockState.db.transaction).not.toHaveBeenCalled();
  });

  it("rejects invalid JSON, control characters, and names over 120 characters", async () => {
    mockState.getSession.mockResolvedValue(session());

    const badJson = await PATCH(createRequest("{not-json"));
    expect(badJson.status).toBe(400);
    expect(await badJson.json()).toEqual({ error: "Invalid JSON body" });

    const controlChar = await PATCH(
      createRequest({ displayName: "Alice\nSmith" }),
    );
    expect(controlChar.status).toBe(400);

    const tooLong = await PATCH(
      createRequest({ displayName: "a".repeat(121) }),
    );
    expect(tooLong.status).toBe(400);
    expect(mockState.db.transaction).not.toHaveBeenCalled();
  });

  it("sets a trimmed custom display name, marks displayNameCustom=true, and invalidates caches", async () => {
    mockState.getSession.mockResolvedValue(session());
    mockState.setUpdatedRows([
      {
        id: "user-1",
        username: "Alice",
        displayName: "Alice Dev",
        displayNameCustom: true,
        avatarUrl: "https://avatars.githubusercontent.com/u/1?v=4",
        email: "alice@example.com",
      },
    ]);

    const response = await PATCH(
      createRequest({ displayName: "  Alice Dev  " }),
    );

    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({
      success: true,
      user: {
        id: "user-1",
        username: "Alice",
        displayName: "Alice Dev",
        displayNameCustom: true,
        avatarUrl: "https://avatars.githubusercontent.com/u/1?v=4",
        email: "alice@example.com",
      },
    });
    expect(mockState.getLastSetValues()).toMatchObject({
      displayName: "Alice Dev",
      displayNameCustom: true,
    });
    expect(mockState.eq).toHaveBeenCalledWith(mockState.users.id, "user-1");
    expect(mockState.lock).toHaveBeenCalledWith("update");
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledWith(mockState.tx);
    expect(mockState.invalidateUserIdentityCaches).toHaveBeenCalledWith({
      usernames: ["Alice"],
      userIds: ["user-1"],
    });
  });

  it("clears custom display name and sets displayNameCustom=false when given empty string or null", async () => {
    mockState.getSession.mockResolvedValue({
      ...session(),
      displayName: "Alice Dev",
      displayNameCustom: true,
    });
    mockState.setUpdatedRows([
      {
        id: "user-1",
        username: "Alice",
        displayName: null,
        displayNameCustom: false,
        avatarUrl: "https://avatars.githubusercontent.com/u/1?v=4",
        email: "alice@example.com",
      },
    ], "Alice Dev");

    const emptyResponse = await PATCH(createRequest({ displayName: "   " }));
    expect(emptyResponse.status).toBe(200);
    expect(mockState.getLastSetValues()).toMatchObject({
      displayName: null,
      displayNameCustom: false,
    });
    expect(mockState.eq).toHaveBeenCalledWith(mockState.users.id, "user-1");

    const nullResponse = await PATCH(createRequest({ displayName: null }));
    expect(nullResponse.status).toBe(200);
    expect(mockState.getLastSetValues()).toMatchObject({
      displayName: null,
      displayNameCustom: false,
    });
    expect(mockState.eq).toHaveBeenNthCalledWith(2, mockState.users.id, "user-1");
    // The second clear is a no-op, even though the session still has the old name.
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledOnce();
    expect(mockState.invalidateUserIdentityCaches).toHaveBeenCalledTimes(2);
    expect(mockState.invalidateUserIdentityCaches).toHaveBeenLastCalledWith({
      usernames: ["Alice"],
      userIds: ["user-1"],
    });
  });

  it("fails the edit before invalidating tags if the revision cannot advance", async () => {
    mockState.getSession.mockResolvedValue(session());
    mockState.setUpdatedRows([{ ...session(), email: null, displayNameCustom: true }], "Another name");
    mockState.advanceExploreCacheRevision.mockRejectedValueOnce(new Error("revision unavailable"));

    const response = await PATCH(createRequest({ displayName: "Alice GitHub" }));

    expect(response.status).toBe(500);
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledWith(mockState.tx);
    expect(mockState.invalidateUserIdentityCaches).not.toHaveBeenCalled();
  });

  it("returns 404 if the authenticated user row is missing", async () => {
    mockState.getSession.mockResolvedValue(session());
    mockState.setUpdatedRows([]);

    const response = await PATCH(createRequest({ displayName: "Alice Dev" }));

    expect(response.status).toBe(404);
    expect(await response.json()).toEqual({ error: "User not found" });
    expect(mockState.advanceExploreCacheRevision).not.toHaveBeenCalled();
    expect(mockState.invalidateUserIdentityCaches).not.toHaveBeenCalled();
  });
});
