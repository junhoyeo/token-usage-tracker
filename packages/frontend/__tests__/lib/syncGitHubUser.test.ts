import { beforeEach, describe, expect, it, vi } from "vitest";

const mockState = vi.hoisted(() => {
  const revalidateTag = vi.fn();
  const revalidatePath = vi.fn();
  const expireExploreCache = vi.fn();
  const advanceExploreCacheRevision = vi.fn(async () => {});
  const revalidateUserGroupLeaderboards = vi.fn(async () => undefined);
  const updateWhere = vi.fn(async () => undefined);
  const updateSet = vi.fn(() => ({ where: updateWhere }));
  const db = {
    select: vi.fn(),
    update: vi.fn(() => ({ set: updateSet })),
    delete: vi.fn(),
    insert: vi.fn(),
    transaction: vi.fn(),
  };

  return {
    revalidateTag,
    revalidatePath,
    expireExploreCache,
    advanceExploreCacheRevision,
    revalidateUserGroupLeaderboards,
    updateWhere,
    updateSet,
    db,
    reset() {
      revalidateTag.mockClear();
      revalidatePath.mockClear();
      expireExploreCache.mockClear();
      advanceExploreCacheRevision.mockReset();
      revalidateUserGroupLeaderboards.mockClear();
      updateWhere.mockClear();
      updateSet.mockClear();
      db.select.mockReset();
      db.update.mockClear();
      db.delete.mockReset();
      db.insert.mockReset();
      db.transaction.mockReset();
    },
  };
});

vi.mock("next/cache", () => ({
  revalidateTag: mockState.revalidateTag,
  revalidatePath: mockState.revalidatePath,
}));

vi.mock("@/lib/explore/cache", () => ({
  expireExploreCache: mockState.expireExploreCache,
}));

vi.mock("@/lib/explore/revision", () => ({
  advanceExploreCacheRevision: mockState.advanceExploreCacheRevision,
}));

vi.mock("@/lib/groups/cache", () => ({
  revalidateUserGroupLeaderboards: mockState.revalidateUserGroupLeaderboards,
}));

vi.mock("@/lib/db", () => ({
  db: mockState.db,
  users: {
    id: "users.id",
    githubId: "users.githubId",
    username: "users.username",
    displayName: "users.displayName",
    displayNameCustom: "users.displayNameCustom",
    avatarUrl: "users.avatarUrl",
    email: "users.email",
    updatedAt: "users.updatedAt",
  },
  userPreviousUsernames: {
    usernameLower: "userPreviousUsernames.usernameLower",
    username: "userPreviousUsernames.username",
    userId: "userPreviousUsernames.userId",
    changedAt: "userPreviousUsernames.changedAt",
  },
}));

import {
  GITHUB_PROFILE_RETRY_COOLDOWN_MS,
  GITHUB_PROFILE_SYNC_TTL_MS,
  fetchGitHubProfileById,
  invalidateUserIdentityCaches,
  isSyntheticReleasedUsername,
  maybeRefreshStaleGitHubUser,
  parseGitHubAvatarOwnerId,
  probeGitHubUsernameOwnership,
  rewriteReturnToForRenamedUser,
  upsertGitHubUserProfile,
} from "../../src/lib/auth/syncGitHubUser";

beforeEach(() => {
  mockState.reset();
  delete process.env.GITHUB_TOKEN;
});

function mockIdentityTransaction(rows: Array<Record<string, unknown>>) {
  const observedProjections: Array<Record<string, unknown>> = [];
  const projectRows = (fields: Record<string, unknown>) => {
    observedProjections.push(fields);
    return rows.map((row) =>
      Object.fromEntries(Object.keys(fields).map((key) => [key, row[key]])),
    );
  };
  mockState.db.select.mockImplementation((fields: Record<string, unknown>) => ({
    from: () => ({ where: () => ({ orderBy: async () => projectRows(fields) }) }),
  }));

  const txUpdateSets: Array<Record<string, unknown>> = [];
  const lookupHolder = vi.fn(async (): Promise<Array<{ id: string }>> => []);
  const tx = {
    select: (fields: Record<string, unknown>) => ({
      from: () => ({
        where: () => ({
          orderBy: () => ({ for: async () => projectRows(fields) }),
          limit: lookupHolder,
        }),
      }),
    }),
    delete: () => ({ where: () => ({ returning: async () => [] }) }),
    update: () => ({
      set: (values: Record<string, unknown>) => {
        txUpdateSets.push(values);
        return { where: async () => undefined };
      },
    }),
    insert: () => ({
      values: () => ({
        onConflictDoUpdate: async () => undefined,
        returning: async () => [{ id: "new-user" }],
      }),
    }),
  };
  mockState.db.transaction.mockImplementation(
    (callback: (tx: unknown) => Promise<unknown>) => callback(tx),
  );
  return { tx, observedProjections, txUpdateSets, lookupHolder };
}

describe("syncGitHubUser helpers", () => {
  it("parses numeric GitHub user IDs from avatars.githubusercontent.com redirect headers", () => {
    expect(
      parseGitHubAvatarOwnerId(
        "https://avatars.githubusercontent.com/u/181460144?v=4",
      ),
    ).toBe(181460144);
    expect(
      parseGitHubAvatarOwnerId("https://identicons.github.com/alice.png"),
    ).toBeNull();
    expect(parseGitHubAvatarOwnerId(null)).toBeNull();
  });

  it("distinguishes parked synthetic handles from real gh-<digits> GitHub logins", async () => {
    expect(isSyntheticReleasedUsername("gh-123")).toBe(false);
    expect(isSyntheticReleasedUsername("gh-181460144")).toBe(false);
    expect(isSyntheticReleasedUsername("__released_181460144")).toBe(true);
    expect(isSyntheticReleasedUsername("__released_181460144-m1abc")).toBe(
      true,
    );

    await invalidateUserIdentityCaches({
      usernames: ["gh-123", "__released_181460144"],
      userIds: ["user-1"],
    });

    expect(mockState.revalidateTag).toHaveBeenCalledWith("user:gh-123", "max");
    expect(mockState.revalidateTag).not.toHaveBeenCalledWith(
      "user:__released_181460144",
      "max",
    );
  });

  it("classifies GitHub avatar HEAD probes without spending REST API quota when current", async () => {
    const currentFetch = vi.fn(
      async () =>
        new Response(null, {
          status: 302,
          headers: {
            location: "https://avatars.githubusercontent.com/u/181460144?v=4",
          },
        }),
    );
    await expect(
      probeGitHubUsernameOwnership(
        "Freakyskittle",
        181460144,
        currentFetch as unknown as typeof fetch,
      ),
    ).resolves.toBe("current");

    const missingFetch = vi.fn(async () => new Response(null, { status: 404 }));
    await expect(
      probeGitHubUsernameOwnership(
        "Jackson57279",
        181460144,
        missingFetch as unknown as typeof fetch,
      ),
    ).resolves.toBe("stale");

    const reassignedFetch = vi.fn(
      async () =>
        new Response(null, {
          status: 302,
          headers: {
            location: "https://avatars.githubusercontent.com/u/999999?v=4",
          },
        }),
    );
    await expect(
      probeGitHubUsernameOwnership(
        "Jackson57279",
        181460144,
        reassignedFetch as unknown as typeof fetch,
      ),
    ).resolves.toBe("stale");
  });

  it("fetches and validates GitHub profiles by immutable numeric ID", async () => {
    const okFetch = vi.fn(
      async () =>
        new Response(
          JSON.stringify({
            id: 181460144,
            login: "Freakyskittle",
            name: "Jackson",
            avatar_url: "https://avatars.githubusercontent.com/u/181460144?v=4",
          }),
          { status: 200 },
        ),
    );

    await expect(
      fetchGitHubProfileById(181460144, okFetch as unknown as typeof fetch),
    ).resolves.toEqual({
      status: "ok",
      user: {
        id: 181460144,
        login: "Freakyskittle",
        name: "Jackson",
        avatar_url: "https://avatars.githubusercontent.com/u/181460144?v=4",
      },
    });

    const rateLimitedFetch = vi.fn(
      async () => new Response("rate limit exceeded", { status: 403 }),
    );
    await expect(
      fetchGitHubProfileById(
        181460144,
        rateLimitedFetch as unknown as typeof fetch,
      ),
    ).resolves.toEqual({
      status: "unavailable",
      statusCode: 403,
    });
  });

  it("rewrites /u/<old-username> returnTo paths after a GitHub rename while leaving other routes untouched", () => {
    expect(
      rewriteReturnToForRenamedUser(
        "/u/Jackson57279?period=last-month",
        "Jackson57279",
        "Freakyskittle",
      ),
    ).toBe("/u/Freakyskittle?period=last-month");

    expect(
      rewriteReturnToForRenamedUser(
        "/u/jackson57279",
        "Jackson57279",
        "Freakyskittle",
      ),
    ).toBe("/u/Freakyskittle");

    expect(
      rewriteReturnToForRenamedUser(
        "/settings",
        "Jackson57279",
        "Freakyskittle",
      ),
    ).toBe("/settings");

    expect(
      rewriteReturnToForRenamedUser(
        "/u/freakyskittle",
        "freakyskittle",
        "Freakyskittle",
      ),
    ).toBe("/u/freakyskittle");
  });

  it("skips probing fresh users, bumps updatedAt when current, and persists a retry cooldown when indeterminate", async () => {
    const now = new Date("2026-12-01T12:00:00.000Z");
    const fetchSpy = vi.fn(
      async () =>
        new Response(null, {
          status: 302,
          headers: {
            location: "https://avatars.githubusercontent.com/u/181460144?v=4",
          },
        }),
    );

    // Fresh user within TTL -> zero network calls.
    await expect(
      maybeRefreshStaleGitHubUser(
        {
          id: "user-1",
          githubId: 181460144,
          username: "Freakyskittle",
          displayName: "Jackson",
          avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
          updatedAt: new Date(now.getTime() - GITHUB_PROFILE_SYNC_TTL_MS + 1000),
        },
        {
          allowInTest: true,
          now,
          fetchImpl: fetchSpy as unknown as typeof fetch,
        },
      ),
    ).resolves.toBeNull();
    expect(fetchSpy).not.toHaveBeenCalled();

    // Stale user whose username still belongs to the same githubId -> HEAD probe only + updatedAt bump.
    await expect(
      maybeRefreshStaleGitHubUser(
        {
          id: "user-1",
          githubId: 181460144,
          username: "Freakyskittle",
          displayName: "Jackson",
          avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
          updatedAt: new Date(now.getTime() - GITHUB_PROFILE_SYNC_TTL_MS - 1000),
        },
        {
          allowInTest: true,
          now,
          fetchImpl: fetchSpy as unknown as typeof fetch,
        },
      ),
    ).resolves.toBeNull();
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    expect(mockState.db.update).toHaveBeenCalledTimes(1);
    expect(mockState.updateSet).toHaveBeenCalledWith({ updatedAt: now });

    mockState.reset();
    const outageFetch = vi.fn(
      async () => new Response("bad gateway", { status: 502 }),
    );
    await expect(
      maybeRefreshStaleGitHubUser(
        {
          id: "user-1",
          githubId: 181460144,
          username: "Freakyskittle",
          displayName: "Jackson",
          avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
          updatedAt: new Date(now.getTime() - GITHUB_PROFILE_SYNC_TTL_MS - 1000),
        },
        {
          allowInTest: true,
          now,
          fetchImpl: outageFetch as unknown as typeof fetch,
        },
      ),
    ).resolves.toBeNull();
    expect(mockState.db.update).toHaveBeenCalledTimes(1);
    expect(mockState.updateSet).toHaveBeenCalledWith({
      updatedAt: new Date(
        now.getTime() -
          (GITHUB_PROFILE_SYNC_TTL_MS - GITHUB_PROFILE_RETRY_COOLDOWN_MS),
      ),
    });
  });

  it("preserves custom displayName on GitHub login/sync while still syncing username and avatar", async () => {
    const existingRow: Record<string, unknown> = {
      id: "user-1",
      githubId: 181460144,
      username: "OldHandle",
      displayName: "My Custom Name",
      displayNameCustom: true,
      avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=3",
      email: "old@example.com",
    };

    const { tx, observedProjections, txUpdateSets } = mockIdentityTransaction([existingRow]);

    const now = new Date("2026-12-07T00:00:00.000Z");
    const result = await upsertGitHubUserProfile(
      {
        githubId: 181460144,
        login: "NewHandle",
        displayName: "GitHub Name",
        avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
        email: "new@example.com",
      },
      { now },
    );

    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledWith(tx);
    expect(observedProjections.length).toBeGreaterThanOrEqual(2);
    for (const projection of observedProjections) {
      expect(projection).toMatchObject({
        displayNameCustom: "users.displayNameCustom",
      });
    }
    expect(result.user).toEqual({
      id: "user-1",
      githubId: 181460144,
      username: "NewHandle",
      displayName: "My Custom Name",
      displayNameCustom: true,
      avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
      email: "new@example.com",
    });
    expect(txUpdateSets[0]).toMatchObject({
      username: "NewHandle",
      displayName: "My Custom Name",
      avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
      email: "new@example.com",
      updatedAt: now,
    });
  });

  it("updates displayName from GitHub when displayNameCustom is false", async () => {
    const existingRow: Record<string, unknown> = {
      id: "user-1",
      githubId: 181460144,
      username: "Alice",
      displayName: "Old GitHub Name",
      displayNameCustom: false,
      avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
      email: "alice@example.com",
    };

    const { tx, txUpdateSets } = mockIdentityTransaction([existingRow]);

    const now = new Date("2026-12-07T00:00:00.000Z");
    const result = await upsertGitHubUserProfile(
      {
        githubId: 181460144,
        login: "Alice",
        displayName: "Updated GitHub Name",
        avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
      },
      { now },
    );

    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledWith(tx);
    expect(result.user.displayName).toBe("Updated GitHub Name");
    expect(result.user.displayNameCustom).toBe(false);
    expect(txUpdateSets[0]).toMatchObject({
      displayName: "Updated GitHub Name",
    });
  });

  it("keeps the revision on an ordinary signup while still expiring Next tags", async () => {
    mockIdentityTransaction([]);
    const result = await upsertGitHubUserProfile({
      githubId: 1, login: "Alice", displayName: "Alice", avatarUrl: "alice.png",
    });
    expect(result.isNewUser).toBe(true);
    expect(mockState.advanceExploreCacheRevision).not.toHaveBeenCalled();
    expect(mockState.expireExploreCache).toHaveBeenCalledOnce();
  });

  it.each([
    { name: "email-only login", avatarUrl: "alice.png", advances: 0 },
    { name: "avatar change", avatarUrl: "new.png", advances: 1 },
  ])("advances the revision $advances times on $name", async ({ avatarUrl, advances }) => {
    mockIdentityTransaction([{
      id: "user-1", githubId: 1, username: "Alice", displayName: "Custom",
      displayNameCustom: true, avatarUrl: "alice.png", email: "old@example.com",
    }]);
    await upsertGitHubUserProfile({
      githubId: 1, login: "Alice", displayName: "GitHub", avatarUrl, email: "new@example.com",
    });
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledTimes(advances);
  });

  it.each([
    { name: "a signup displacing a prior holder", swap: false },
    { name: "a two-way username swap", swap: true },
  ])("advances the revision once for $name", async ({ swap }) => {
    const claimant = { id: "user-1", githubId: 1, username: "OldName" };
    const holder = { id: "user-2", githubId: 2, username: "Alice" };
    const { tx, lookupHolder } = mockIdentityTransaction(swap ? [claimant, holder] : [holder]);
    if (swap) lookupHolder.mockResolvedValueOnce([{ id: claimant.id }]);
    const fetchImpl: typeof fetch = async (input) => {
      const id = Number(String(input).split("/").at(-1));
      const login = id === 1 ? "Alice" : swap ? "OldName" : "Released";
      return Response.json({ id, login, name: login, avatar_url: `${id}.png` });
    };

    const result = await upsertGitHubUserProfile(
      { githubId: 1, login: "Alice", displayName: "Alice", avatarUrl: "1.png" },
      { fetchImpl },
    );
    expect(result.isNewUser).toBe(!swap);
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledOnce();
    expect(mockState.advanceExploreCacheRevision).toHaveBeenCalledWith(tx);
  });
});
