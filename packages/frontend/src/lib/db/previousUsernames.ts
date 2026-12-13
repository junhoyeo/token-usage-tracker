import { eq } from "drizzle-orm";
import * as dbModule from "@/lib/db";
import type { db } from "@/lib/db";
import {
  getSingleUsernameMatch,
  normalizeUsernameCacheKey,
  usernameEqualsIgnoreCase,
  USERNAME_LOOKUP_LIMIT,
} from "./usernameLookup";

type PreviousUsernameLookupDb = Pick<typeof db, "select">;

function getPreviousUsernamesTable() {
  try {
    return dbModule.userPreviousUsernames ?? null;
  } catch {
    return null;
  }
}

function getUsersTable() {
  try {
    return dbModule.users ?? null;
  } catch {
    return null;
  }
}

/**
 * Case-only differences permanently belong to the same account (`308`), whereas
 * a renamed GitHub handle is released on GitHub and could later be registered
 * by a different user (`307`).
 */
export function usernameRedirectStatus(
  requestedUsername: string,
  canonicalUsername: string,
): 307 | 308 {
  return normalizeUsernameCacheKey(requestedUsername) ===
    normalizeUsernameCacheKey(canonicalUsername)
    ? 308
    : 307;
}

/**
 * Look up the owning `user_id` for a previously used GitHub username when no
 * active `users` row currently holds that handle.
 */
export async function findPreviousUsernameUserId(
  dbClient: PreviousUsernameLookupDb,
  username: string,
): Promise<string | null> {
  const previousTable = getPreviousUsernamesTable();
  if (!previousTable || typeof dbClient?.select !== "function") {
    return null;
  }

  const rows = await dbClient
    .select({ userId: previousTable.userId })
    .from(previousTable)
    .where(
      eq(previousTable.usernameLower, normalizeUsernameCacheKey(username)),
    )
    .limit(1);

  return rows[0]?.userId ?? null;
}

/** Resolve the active owner or follow an alias by UUID, outside data caches. */
export async function resolvePublicUsernameOwner(
  dbClient: PreviousUsernameLookupDb,
  username: string,
) {
  const usersTable = dbModule.users;
  const fields = {
    id: usersTable.id,
    githubId: usersTable.githubId,
    username: usersTable.username,
    displayName: usersTable.displayName,
    avatarUrl: usersTable.avatarUrl,
    createdAt: usersTable.createdAt,
    updatedAt: usersTable.updatedAt,
    // Public readers need the owner's hide list to filter what they show.
    hiddenUsage: usersTable.hiddenUsage,
  };
  const matches = await dbClient
    .select(fields)
    .from(usersTable)
    .where(usernameEqualsIgnoreCase(username))
    .limit(USERNAME_LOOKUP_LIMIT);
  const active = getSingleUsernameMatch(matches, username);
  if (active) return active;

  const previousTable = getPreviousUsernamesTable();
  if (!previousTable) return null;
  const [owner] = await dbClient
    .select(fields)
    .from(previousTable)
    .innerJoin(usersTable, eq(previousTable.userId, usersTable.id))
    .where(eq(previousTable.usernameLower, normalizeUsernameCacheKey(username)))
    .limit(1);
  return owner ?? null;
}

/**
 * Resolve the current canonical username for an account that previously held
 * `username`. Caller must check active `users` first so a newly registered
 * owner of the released GitHub handle always takes precedence.
 */
export async function findCanonicalUsernameByPreviousUsername(
  dbClient: PreviousUsernameLookupDb,
  username: string,
): Promise<string | null> {
  const userId = await findPreviousUsernameUserId(dbClient, username);
  const usersTable = getUsersTable();
  if (!userId || !usersTable) {
    return null;
  }

  const ownerRows = await dbClient
    .select({ username: usersTable.username })
    .from(usersTable)
    .where(eq(usersTable.id, userId))
    .limit(1);

  return ownerRows[0]?.username ?? null;
}

/**
 * Return all recorded previous usernames for `userId` so cache paths can be
 * invalidated before cascading account deletion.
 */
export async function listPreviousUsernamesForUser(
  dbClient: Partial<PreviousUsernameLookupDb>,
  userId: string,
): Promise<string[]> {
  const previousTable = getPreviousUsernamesTable();
  if (!previousTable || typeof dbClient?.select !== "function") {
    return [];
  }

  const rows = await dbClient
    .select({ username: previousTable.username })
    .from(previousTable)
    .where(eq(previousTable.userId, userId));
  return rows.map((row) => row.username);
}
