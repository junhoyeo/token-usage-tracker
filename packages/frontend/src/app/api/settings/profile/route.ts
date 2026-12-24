import { NextResponse } from "next/server";
import { eq } from "drizzle-orm";
import { db, users } from "@/lib/db";
import { getSessionFromRequest } from "@/lib/auth/requestSession";
import { invalidateUserIdentityCaches } from "@/lib/auth/syncGitHubUser";
import { advanceExploreCacheRevision } from "@/lib/explore/revision";
import { UpdateProfileDisplayNameSchema } from "@/lib/validation/displayName";

/**
 * PATCH /api/settings/profile
 *
 * Set or clear (`displayName: null` / `""`) a user-controlled display name.
 * Setting a non-empty value marks `display_name_custom = true` so subsequent
 * GitHub OAuth logins and profile syncs preserve it. Clearing resets
 * `display_name_custom = false` and clears `display_name` so GitHub sync can
 * populate it again.
 */
export async function PATCH(request: Request) {
  try {
    const session = await getSessionFromRequest(request, {
      allowAuthorizationHeader: false,
    });
    if (!session) {
      return NextResponse.json(
        { error: "Not authenticated" },
        { status: 401 },
      );
    }

    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return NextResponse.json(
        { error: "Invalid JSON body" },
        { status: 400 },
      );
    }

    const parsed = UpdateProfileDisplayNameSchema.safeParse(body);
    if (!parsed.success) {
      return NextResponse.json(
        {
          error: "Invalid request body",
          details: parsed.error.issues.map((issue) => issue.message),
        },
        { status: 400 },
      );
    }

    const { displayName } = parsed.data;
    const displayNameCustom = displayName !== null;
    const updatedAt = new Date();

    const updated = await db.transaction(async (tx) => {
      // The session may predate a concurrent GitHub sync or another profile edit.
      const userCondition = eq(users.id, session.id);
      const [current] = await tx
        .select({ displayName: users.displayName })
        .from(users)
        .where(userCondition)
        .for("update");
      if (!current) return null;

      const [row] = await tx
        .update(users)
        .set({ displayName, displayNameCustom, updatedAt })
        .where(userCondition)
        .returning({
          id: users.id,
          username: users.username,
          displayName: users.displayName,
          displayNameCustom: users.displayNameCustom,
          avatarUrl: users.avatarUrl,
          email: users.email,
        });
      if (row && row.displayName !== current.displayName) {
        await advanceExploreCacheRevision(tx);
      }
      return row;
    });

    if (!updated) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    try {
      await invalidateUserIdentityCaches({
        usernames: [updated.username],
        userIds: [updated.id],
      });
    } catch (e) {
      console.error("Cache invalidation failed after profile update:", e);
    }

    return NextResponse.json({
      success: true,
      user: updated,
    });
  } catch (error) {
    console.error("Profile update error:", error);
    return NextResponse.json(
      { error: "Failed to update profile" },
      { status: 500 },
    );
  }
}
