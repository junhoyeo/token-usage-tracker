import { cookies } from "next/headers";
import { db, sessions, users } from "@/lib/db";
import { eq, and, gt } from "drizzle-orm";
import { generateRandomString, hashToken } from "./utils";
import { authenticatePersonalToken } from "./personalTokens";

const SESSION_COOKIE_NAME = "tt_session";
const SESSION_DURATION_MS = 30 * 24 * 60 * 60 * 1000; // 30 days

export interface SessionUser {
  id: string;
  username: string;
  displayName: string | null;
  displayNameCustom?: boolean;
  avatarUrl: string | null;
  /**
   * GitHub's immutable numeric account id, used for admin gating — usernames
   * can be renamed and released, so they are not a safe identity to authorize
   * against.
   *
   * Null for sessions established with a personal API token, which does not
   * carry it. That is deliberate: it makes admin checks fail closed for token
   * auth rather than depending on every admin route remembering to opt out.
   */
  githubId: number | null;
}

/**
 * Get current session from request cookies.
 * Returns null if no valid session exists.
 */
export async function getSession(): Promise<SessionUser | null> {
  const cookieStore = await cookies();
  const sessionToken = cookieStore.get(SESSION_COOKIE_NAME)?.value;

  if (!sessionToken) {
    return null;
  }

  const sessionTokenHash = hashToken(sessionToken);

  const result = await db
    .select({
      session: sessions,
      user: users,
    })
    .from(sessions)
    .innerJoin(users, eq(sessions.userId, users.id))
    .where(
      and(eq(sessions.tokenHash, sessionTokenHash), gt(sessions.expiresAt, new Date()))
    )
    .limit(1);

  if (result.length === 0) {
    return null;
  }

  const { user } = result[0];

  return {
    id: user.id,
    username: user.username,
    displayName: user.displayName,
    ...(typeof user.displayNameCustom === "boolean"
      ? { displayNameCustom: user.displayNameCustom }
      : {}),
    avatarUrl: user.avatarUrl,
    githubId: user.githubId,
  };
}

/**
 * Create a new session for a user.
 */
export async function createSession(
  userId: string,
  options: { source?: "web" | "cli"; userAgent?: string } = {}
): Promise<string> {
  const token = generateRandomString(64);
  const tokenHash = hashToken(token);
  const expiresAt = new Date(Date.now() + SESSION_DURATION_MS);

  await db.insert(sessions).values({
    userId,
    tokenHash,
    expiresAt,
    source: options.source ?? "web",
    userAgent: options.userAgent,
  });

  return token;
}

/**
 * Set session cookie.
 */
export async function setSessionCookie(token: string): Promise<void> {
  const cookieStore = await cookies();

  cookieStore.set(SESSION_COOKIE_NAME, token, {
    httpOnly: true,
    secure: process.env.NODE_ENV === "production",
    sameSite: "lax",
    maxAge: SESSION_DURATION_MS / 1000,
    path: "/",
  });
}

/**
 * Clear session cookie and delete session from database.
 */
export async function clearSession(): Promise<void> {
  const cookieStore = await cookies();
  const sessionToken = cookieStore.get(SESSION_COOKIE_NAME)?.value;

  if (sessionToken) {
    await db.delete(sessions).where(eq(sessions.tokenHash, hashToken(sessionToken)));
  }

  cookieStore.delete(SESSION_COOKIE_NAME);
}

/**
 * Validate API token for CLI requests.
 * Returns the user if token is valid, null otherwise.
 */
export async function validateApiToken(
  token: string
): Promise<SessionUser | null> {
  const result = await authenticatePersonalToken(token);

  if (result.status !== "valid") {
    return null;
  }

  return {
    id: result.userId,
    username: result.username,
    displayName: result.displayName,
    avatarUrl: result.avatarUrl,
    // authenticatePersonalToken does not select github_id. Left null rather
    // than widening that query: admin actions should not be reachable with a
    // long-lived CLI token in the first place.
    githubId: null,
  };
}

/**
 * Get session from Authorization header (for API routes).
 */
export async function getSessionFromHeader(
  request: Request
): Promise<SessionUser | null> {
  const authHeader = request.headers.get("Authorization");

  if (!authHeader) {
    return null;
  }

  // Support "Bearer <token>" format
  const token = authHeader.startsWith("Bearer ")
    ? authHeader.slice(7)
    : authHeader;

  if (token.startsWith("tt_")) {
    return validateApiToken(token);
  }

  return null;
}
