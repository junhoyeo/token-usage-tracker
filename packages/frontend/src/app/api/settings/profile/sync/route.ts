import { NextResponse } from "next/server";
import { getSessionFromRequest } from "@/lib/auth/requestSession";
import { syncGitHubUserById } from "@/lib/auth/syncGitHubUser";

export async function POST(request: Request) {
  try {
    const session = await getSessionFromRequest(request, {
      allowAuthorizationHeader: false,
    });
    if (!session) {
      return NextResponse.json({ error: "Not authenticated" }, { status: 401 });
    }

    if (typeof session.githubId !== "number" || session.githubId <= 0) {
      return NextResponse.json(
        {
          error: "GitHub session required",
          fallbackAuthUrl: "/api/auth/github?returnTo=/settings",
        },
        { status: 400 },
      );
    }

    const result = await syncGitHubUserById(session.id, session.githubId);

    if (result.status === "not_found") {
      return NextResponse.json(
        { error: "GitHub account was not found" },
        { status: 404 },
      );
    }

    if (result.status === "unavailable") {
      return NextResponse.json(
        {
          error: "GitHub profile sync is temporarily unavailable",
          fallbackAuthUrl: "/api/auth/github?returnTo=/settings",
        },
        { status: 503 },
      );
    }

    return NextResponse.json({
      user: {
        id: result.user.id,
        username: result.user.username,
        displayName: result.user.displayName,
        ...(typeof result.user.displayNameCustom === "boolean"
          ? { displayNameCustom: result.user.displayNameCustom }
          : {}),
        avatarUrl: result.user.avatarUrl,
        email: result.user.email,
      },
      previousUsername: result.previousUsername,
      usernameChanged: result.usernameChanged,
    });
  } catch (error) {
    console.error("GitHub profile sync error:", error);
    return NextResponse.json(
      { error: "Failed to sync profile from GitHub" },
      { status: 500 },
    );
  }
}
