import { NextResponse } from "next/server";
import { eq } from "drizzle-orm";
import { db, submissions, users } from "@/lib/db";
import { getSessionFromRequest } from "@/lib/auth/requestSession";
import { advanceExploreCacheRevision } from "@/lib/explore/revision";
import { normalizeHiddenUsage, parseHiddenUsage, type HiddenUsage } from "@/lib/hiddenUsage";
import { normalizeMcpVisibility, parseMcpVisibility, submittedMcpNames } from "@/lib/hiddenUsage/mcp";
import { visibilityRevision } from "@/lib/hiddenUsage/visibilityRevision";
import { invalidateHiddenUsageCaches } from "@/lib/hiddenUsage/cache";
import { getSubmittedUsageEntries } from "@/lib/hiddenUsage/entries";
import { UpdateHiddenUsageSchema } from "@/lib/validation/hiddenUsage";

const EMPTY: HiddenUsage = { clients: [], models: [] };

/**
 * GET /api/settings/hidden-usage
 *
 * Only the signed-in owner sees the hide lists and unfiltered MCP server names.
 * Users can turn off MCP publication before their first submission.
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
        .select({ hiddenUsage: users.hiddenUsage, mcpServers: submissions.mcpServers })
        .from(users)
        .leftJoin(submissions, eq(submissions.userId, users.id))
        .where(eq(users.id, session.id))
        .limit(1),
      getSubmittedUsageEntries(session.id),
    ]);
    if (!user) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    return NextResponse.json({
      revision: visibilityRevision(session.id, user.hiddenUsage),
      hidden: parseHiddenUsage(user.hiddenUsage) ?? EMPTY,
      entries,
      mcp: {
        ...parseMcpVisibility(user.hiddenUsage),
        names: submittedMcpNames(user.mcpServers),
      },
    }, { headers: { "Cache-Control": "private, no-store" } });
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
 * Replaces client and model preferences, and MCP preferences if supplied.
 * A name need not be present in the latest submission to stay hidden.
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

    const hidden = normalizeHiddenUsage(parsed.data);
    const result = await db.transaction(async (tx) => {
      const [current] = await tx
        .select({ username: users.username, hiddenUsage: users.hiddenUsage })
        .from(users)
        .where(eq(users.id, session.id))
        .for("update")
        .limit(1);
      if (!current) return null;

      // A stale tab must not silently undo a newer hide-all or per-name choice.
      // Legacy forms can only change clients and models and have no revision.
      if (
        (parsed.data.mcp || parsed.data.revision !== undefined) &&
        parsed.data.revision !== visibilityRevision(session.id, current.hiddenUsage)
      ) {
        return { conflict: true } as const;
      }
      const previousMcp = parseMcpVisibility(current.hiddenUsage);
      const mcp = parsed.data.mcp ? normalizeMcpVisibility(parsed.data.mcp) : previousMcp;
      const usageChanged = JSON.stringify(parseHiddenUsage(current.hiddenUsage)) !== JSON.stringify(hidden);
      const mcpChanged = JSON.stringify(previousMcp) !== JSON.stringify(mcp);
      const hiddenUsage = mcp.hideAll || mcp.hidden.length ? { ...(hidden ?? EMPTY), mcp } : hidden;
      if (usageChanged || mcpChanged) {
        await tx.update(users).set({ hiddenUsage }).where(eq(users.id, session.id));
        // MCP names only appear on profiles, never in cross-user rollups.
        if (usageChanged) await advanceExploreCacheRevision(tx);
      }
      return {
        username: current.username, usageChanged, mcpChanged, mcp,
        revision: visibilityRevision(session.id, hiddenUsage),
      };
    });

    if (!result) {
      return NextResponse.json({ error: "User not found" }, { status: 404 });
    }

    if ("conflict" in result) {
      return NextResponse.json(
        { error: "Visibility settings changed. Reload the page before saving again." },
        { status: 409 },
      );
    }

    if (result.usageChanged || result.mcpChanged) {
      await invalidateHiddenUsageCaches({
        id: session.id,
        username: result.username,
        profileOnly: !result.usageChanged,
      });
    }

    return NextResponse.json({
      success: true, revision: result.revision, hidden: hidden ?? EMPTY, mcp: result.mcp,
    });
  } catch {
    // A database error can include the private names in its bound parameters.
    console.error("Hidden usage update failed");
    return NextResponse.json(
      { error: "Failed to update hidden usage" },
      { status: 500 },
    );
  }
}
