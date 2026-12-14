import { NextResponse } from "next/server";
import { eq } from "drizzle-orm";
import { db, users } from "@/lib/db";
import { getSessionFromRequest } from "@/lib/auth/requestSession";
import { advanceExploreCacheRevision } from "@/lib/explore/revision";
import { normalizeHiddenUsage, parseHiddenUsage, type HiddenUsage } from "@/lib/hiddenUsage";
import { invalidateHiddenUsageCaches } from "@/lib/hiddenUsage/cache";
import { getSubmittedUsageEntries } from "@/lib/hiddenUsage/entries";
import { UpdateHiddenUsageSchema } from "@/lib/validation/hiddenUsage";

const EMPTY: HiddenUsage = { clients: [], models: [] };

/**
 * GET /api/settings/hidden-usage
 *
 * The signed-in user's hide list, and every client and model in their stored
 * usage (with lifetime totals) to choose from. Owner-only: the hide list is
 * never part of any public response.
 */
export async function GET(request: Request) {
  try {
    const session = await getSessionFromRequest(request, {
      allowAuthorizationHeader: false,
    });
    if (!session) {
      return NextResponse.json({ error: "Not authenticated" }, { status: 401 });
    }

    const [[user], entries] = await Promise.all([
      db
        .select({ hiddenUsage: users.hiddenUsage })
        .from(users)
        .where(eq(users.id, session.id))
        .limit(1),
      getSubmittedUsageEntries(session.id),
    ]);
    if (!user) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    return NextResponse.json({
      hidden: parseHiddenUsage(user.hiddenUsage) ?? EMPTY,
      entries,
    });
  } catch (error) {
    console.error("Hidden usage read error:", error);
    return NextResponse.json(
      { error: "Failed to load hidden usage" },
      { status: 500 },
    );
  }
}

/**
 * PUT /api/settings/hidden-usage
 *
 * Replaces the hide list with `{ clients, models }`. Entries need not occur in
 * the stored usage: hiding a model before it is submitted keeps it hidden
 * when it arrives. Stored usage rows are never modified.
 */
export async function PUT(request: Request) {
  try {
    const session = await getSessionFromRequest(request, {
      allowAuthorizationHeader: false,
    });
    if (!session) {
      return NextResponse.json({ error: "Not authenticated" }, { status: 401 });
    }

    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return NextResponse.json({ error: "Invalid JSON body" }, { status: 400 });
    }

    const parsed = UpdateHiddenUsageSchema.safeParse(body);
    if (!parsed.success) {
      return NextResponse.json(
        {
          error: "Invalid request body",
          details: parsed.error.issues.map((issue) => issue.message),
        },
        { status: 400 },
      );
    }

    const hiddenUsage = normalizeHiddenUsage(parsed.data);
    const result = await db.transaction(async (tx) => {
      const [current] = await tx
        .select({ username: users.username, hiddenUsage: users.hiddenUsage })
        .from(users)
        .where(eq(users.id, session.id))
        .for("update")
        .limit(1);
      if (!current) return null;

      const changed =
        JSON.stringify(parseHiddenUsage(current.hiddenUsage)) !== JSON.stringify(hiddenUsage);
      if (changed) {
        await tx
          .update(users)
          .set({ hiddenUsage })
          .where(eq(users.id, session.id));
        // Explore rollups are cached across users; a fresh namespace keeps
        // a cached model page from still listing a newly hidden model.
        await advanceExploreCacheRevision(tx);
      }
      return { username: current.username, changed };
    });

    if (!result) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    if (result.changed) {
      await invalidateHiddenUsageCaches({ id: session.id, username: result.username });
    }

    return NextResponse.json({
      success: true,
      hidden: hiddenUsage ?? EMPTY,
    });
  } catch (error) {
    console.error("Hidden usage update error:", error);
    return NextResponse.json(
      { error: "Failed to update hidden usage" },
      { status: 500 },
    );
  }
}
