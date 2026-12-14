import { NextResponse } from "next/server";
import { getSession } from "@/lib/auth/session";
import { maybeRefreshStaleGitHubUserById } from "@/lib/auth/syncGitHubUser";

export async function GET() {
  const session = await getSession();
  if (!session) {
    return NextResponse.json({
      user: null,
    });
  }

  const refreshed = await maybeRefreshStaleGitHubUserById(session.id);

  return NextResponse.json({
    user: refreshed
      ? {
          ...session,
          username: refreshed.username,
          displayName: refreshed.displayName,
          ...(typeof refreshed.displayNameCustom === "boolean"
            ? { displayNameCustom: refreshed.displayNameCustom }
            : {}),
          avatarUrl: refreshed.avatarUrl,
        }
      : session,
  });
}
