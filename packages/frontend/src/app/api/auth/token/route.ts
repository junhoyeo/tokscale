import { NextResponse } from "next/server";
import { authenticatePersonalToken } from "@/lib/auth/personalTokens";
import { getBearerToken } from "@/lib/auth/bearerToken";
import {
  GITHUB_FORCED_PROBE_COOLDOWN_MS,
  maybeRefreshStaleGitHubUserById,
} from "@/lib/auth/syncGitHubUser";

export async function GET(request: Request) {
  try {
    const token = getBearerToken(request.headers.get("Authorization"));
    if (!token) {
      return NextResponse.json(
        { error: "Missing or invalid Authorization header" },
        { status: 401 }
      );
    }

    const authResult = await authenticatePersonalToken(token, {
      touchLastUsedAt: false,
    });

    if (authResult.status === "invalid") {
      return NextResponse.json({ error: "Invalid API token" }, { status: 401 });
    }

    if (authResult.status === "expired") {
      return NextResponse.json(
        { error: "API token has expired" },
        { status: 401 }
      );
    }

    const forceProbe = new URL(request.url).searchParams.get("sync") === "1";
    const refreshed = await maybeRefreshStaleGitHubUserById(authResult.userId, {
      ...(forceProbe ? { ttlMs: GITHUB_FORCED_PROBE_COOLDOWN_MS } : {}),
    });

    return NextResponse.json({
      user: {
        username: refreshed ? refreshed.username : authResult.username,
        displayName: refreshed ? refreshed.displayName : authResult.displayName,
        avatarUrl: refreshed ? refreshed.avatarUrl : authResult.avatarUrl,
      },
    });
  } catch (error) {
    console.error("Token auth error:", error);
    return NextResponse.json(
      { error: "Failed to validate token" },
      { status: 500 }
    );
  }
}
