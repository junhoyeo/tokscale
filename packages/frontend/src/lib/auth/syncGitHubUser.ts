import { and, eq, sql } from "drizzle-orm";
import { revalidatePath, revalidateTag } from "next/cache";
import { db, userPreviousUsernames, users } from "@/lib/db";
import {
  normalizeUsernameCacheKey,
  revalidateUsernamePaths,
  usernameEqualsIgnoreCase,
} from "@/lib/db/usernameLookup";
import { expireExploreCache } from "@/lib/explore/cache";
import { revalidateUserGroupLeaderboards } from "@/lib/groups/cache";
import { isValidGitHubUsername } from "@/lib/validation/username";

export const GITHUB_PROFILE_SYNC_TTL_MS = 60 * 60 * 1000;
export const GITHUB_PROFILE_RETRY_COOLDOWN_MS = 5 * 60 * 1000;
export const GITHUB_FORCED_PROBE_COOLDOWN_MS = 60 * 1000;
const GITHUB_AVATAR_PROBE_TIMEOUT_MS = 2500;
const GITHUB_API_TIMEOUT_MS = 5000;
// Uses underscores, which are illegal in real GitHub logins (`^[a-zA-Z0-9-]{1,39}$`),
// so parked squatter handles can never collide with or misclassify real accounts
// such as `gh-123`.
const SYNTHETIC_RELEASED_USERNAME_PREFIX = "__released_";

export interface PublicGitHubProfile {
  id: number;
  login: string;
  name: string | null;
  avatar_url: string;
}

export type FetchGitHubProfileByIdResult =
  | { status: "ok"; user: PublicGitHubProfile }
  | { status: "not_found" }
  | { status: "unavailable"; statusCode?: number };

export type GitHubUsernameProbeStatus = "current" | "stale" | "indeterminate";

export interface SyncedUserRecord {
  id: string;
  githubId: number;
  username: string;
  displayName: string | null;
  avatarUrl: string | null;
  email: string | null;
}

export interface UpsertGitHubUserResult {
  user: SyncedUserRecord;
  isNewUser: boolean;
  previousUsername: string | null;
  usernameChanged: boolean;
}

export interface StaleCheckUser {
  id: string;
  githubId: number | null | undefined;
  username: string;
  displayName: string | null;
  avatarUrl: string | null;
  updatedAt: Date | string | null | undefined;
}

type FetchLike = typeof fetch;

export function isSyntheticReleasedUsername(username: string): boolean {
  return /^__released_\d+(?:-[a-z0-9]+)?$/.test(username);
}

/**
 * Extract the numeric GitHub user id from a `github.com/<login>.png` redirect
 * `Location` header (`https://avatars.githubusercontent.com/u/<id>?v=4`).
 */
export function parseGitHubAvatarOwnerId(
  locationHeader: string | null,
): number | null {
  if (!locationHeader) return null;

  try {
    const url = new URL(locationHeader, "https://github.com");
    if (url.hostname !== "avatars.githubusercontent.com") {
      return null;
    }
    const match = /^\/u\/(\d+)(?:\/|$)/.exec(url.pathname);
    if (!match) return null;
    const parsed = Number.parseInt(match[1], 10);
    return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : null;
  } catch {
    return null;
  }
}

/**
 * Probe `https://github.com/<username>.png` (`redirect: "manual"`) to check
 * whether `<username>` still belongs to `expectedGithubId` without spending
 * `api.github.com`'s 60 req/hr unauthenticated rate limit.
 */
export async function probeGitHubUsernameOwnership(
  username: string,
  expectedGithubId: number,
  fetchImpl: FetchLike = fetch,
): Promise<GitHubUsernameProbeStatus> {
  if (!isValidGitHubUsername(username)) {
    return "indeterminate";
  }

  try {
    const response = await fetchImpl(
      `https://github.com/${encodeURIComponent(username)}.png`,
      {
        method: "HEAD",
        redirect: "manual",
        headers: {
          "User-Agent": "tokscale",
        },
        signal: AbortSignal.timeout(GITHUB_AVATAR_PROBE_TIMEOUT_MS),
      },
    );

    if (response.status === 404) {
      return "stale";
    }

    if (response.status >= 300 && response.status < 400) {
      const ownerId = parseGitHubAvatarOwnerId(
        response.headers.get("location"),
      );
      if (ownerId === expectedGithubId) {
        return "current";
      }
      if (ownerId !== null && ownerId !== expectedGithubId) {
        return "stale";
      }
    }

    return "indeterminate";
  } catch {
    return "indeterminate";
  }
}

/**
 * Look up a user's current public GitHub profile by immutable numeric
 * `githubId` (`GET https://api.github.com/user/<githubId>`).
 */
export async function fetchGitHubProfileById(
  githubId: number,
  fetchImpl: FetchLike = fetch,
): Promise<FetchGitHubProfileByIdResult> {
  if (!Number.isSafeInteger(githubId) || githubId <= 0) {
    return { status: "unavailable" };
  }

  const headers: Record<string, string> = {
    Accept: "application/vnd.github+json",
    "User-Agent": "tokscale",
  };
  const serverToken = process.env.GITHUB_TOKEN?.trim();
  if (serverToken) {
    headers.Authorization = `Bearer ${serverToken}`;
  }

  try {
    const response = await fetchImpl(
      `https://api.github.com/user/${githubId}`,
      {
        headers,
        cache: "no-store",
        signal: AbortSignal.timeout(GITHUB_API_TIMEOUT_MS),
      },
    );

    if (response.status === 404) {
      return { status: "not_found" };
    }

    if (!response.ok) {
      return { status: "unavailable", statusCode: response.status };
    }

    const payload = (await response.json()) as Partial<PublicGitHubProfile>;
    if (
      typeof payload.id !== "number" ||
      payload.id !== githubId ||
      typeof payload.login !== "string" ||
      !isValidGitHubUsername(payload.login) ||
      typeof payload.avatar_url !== "string"
    ) {
      return { status: "unavailable" };
    }

    return {
      status: "ok",
      user: {
        id: payload.id,
        login: payload.login,
        name: typeof payload.name === "string" ? payload.name : null,
        avatar_url: payload.avatar_url,
      },
    };
  } catch {
    return { status: "unavailable" };
  }
}

export async function invalidateUserIdentityCaches(options: {
  usernames: Iterable<string>;
  userIds: Iterable<string>;
}): Promise<void> {
  const uniqueUsernames = Array.from(
    new Set(
      Array.from(options.usernames).filter(
        (name) => name.length > 0 && !isSyntheticReleasedUsername(name),
      ),
    ),
  );
  const uniqueUserIds = Array.from(new Set(options.userIds));

  if (uniqueUsernames.length === 0 && uniqueUserIds.length === 0) {
    return;
  }

  try {
    expireExploreCache();
  } catch {
    // Best-effort outside Next.js request context.
  }

  for (const userId of uniqueUserIds) {
    try {
      await revalidateUserGroupLeaderboards(userId);
    } catch {
      // Best-effort cache invalidation.
    }
  }

  try {
    revalidateTag("leaderboard", "max");
    revalidateTag("user-rank", "max");
    revalidatePath("/leaderboard");
    revalidatePath("/profile");

    for (const username of uniqueUsernames) {
      const cacheKey = normalizeUsernameCacheKey(username);
      revalidateTag(`user:${cacheKey}`, "max");
      revalidateTag(`user-rank:${cacheKey}`, "max");
      revalidateTag(`embed-user:${cacheKey}`, "max");
      revalidateTag(`embed-user:${cacheKey}:tokens`, "max");
      revalidateTag(`embed-user:${cacheKey}:cost`, "max");
      revalidateUsernamePaths(username);
    }
  } catch {
    // Best-effort outside Next.js request context.
  }
}

async function buildReleasedFallbackUsername(
  tx: Pick<typeof db, "select">,
  githubId: number,
): Promise<string> {
  const base = `${SYNTHETIC_RELEASED_USERNAME_PREFIX}${githubId}`;
  const existing = await tx
    .select({ id: users.id })
    .from(users)
    .where(usernameEqualsIgnoreCase(base))
    .limit(1);
  if (existing.length === 0) {
    return base;
  }
  return `${base}-${Date.now().toString(36)}`.slice(0, 39);
}

/**
 * Rewrite an OAuth `returnTo` path when it points to the user's previous `/u/`
 * profile URL so post-login redirect lands directly on the canonical handle.
 */
export function rewriteReturnToForRenamedUser(
  returnTo: string,
  previousUsername: string | null,
  currentUsername: string,
): string {
  if (
    !previousUsername ||
    normalizeUsernameCacheKey(previousUsername) ===
      normalizeUsernameCacheKey(currentUsername)
  ) {
    return returnTo;
  }

  try {
    const parsed = new URL(returnTo, "http://tokscale.internal");
    const segments = parsed.pathname.split("/");
    if (
      segments[1] === "u" &&
      segments[2] &&
      normalizeUsernameCacheKey(decodeURIComponent(segments[2])) ===
        normalizeUsernameCacheKey(previousUsername)
    ) {
      segments[2] = encodeURIComponent(currentUsername);
      parsed.pathname = segments.join("/");
      return `${parsed.pathname}${parsed.search}${parsed.hash}`;
    }
  } catch {
    // Keep original sanitized path if URL parsing fails.
  }

  return returnTo;
}

async function persistGitHubUserProfile(
  input: {
    githubId: number;
    login: string;
    displayName: string | null;
    avatarUrl: string;
    email?: string | null;
    expectedUserId?: string;
    allowCreate: boolean;
  },
  options: {
    fetchImpl?: FetchLike;
    now?: Date;
  } = {},
): Promise<UpsertGitHubUserResult | null> {
  const fetchImpl = options.fetchImpl ?? fetch;
  const now = options.now ?? new Date();
  const normalizedLogin = normalizeUsernameCacheKey(input.login);

  // Check before opening the write transaction whether another Tokscale account
  // is still squatting on `input.login` after renaming or deleting on GitHub.
  const preExistingConflicts = await db
    .select({
      id: users.id,
      githubId: users.githubId,
      username: users.username,
    })
    .from(users)
    .where(
      and(
        usernameEqualsIgnoreCase(input.login),
        sql`${users.githubId} <> ${input.githubId}`,
      ),
    )
    .limit(2);

  const resolvedConflictProfiles = new Map<number, PublicGitHubProfile>();
  for (const conflict of preExistingConflicts) {
    const refreshed = await fetchGitHubProfileById(
      conflict.githubId,
      fetchImpl,
    );
    if (
      refreshed.status === "ok" &&
      normalizeUsernameCacheKey(refreshed.user.login) !== normalizedLogin
    ) {
      resolvedConflictProfiles.set(conflict.githubId, refreshed.user);
    }
  }

  const invalidatedUsernames = new Set<string>();
  const invalidatedUserIds = new Set<string>();
  let publicProfileChanged = false;

  const txResult = await db.transaction(async (tx) => {
    const existingRows = await tx
      .select({
        id: users.id,
        githubId: users.githubId,
        username: users.username,
        displayName: users.displayName,
        avatarUrl: users.avatarUrl,
        email: users.email,
      })
      .from(users)
      .where(
        input.expectedUserId
          ? and(
              eq(users.id, input.expectedUserId),
              eq(users.githubId, input.githubId),
            )
          : eq(users.githubId, input.githubId),
      )
      .limit(1);

    const existingUser = existingRows[0] ?? null;

    // Background/settings refreshes must never recreate an account that was
    // deleted while the GitHub lookup was in flight.
    if (!existingUser && !input.allowCreate) {
      return null;
    }

    // Vacate any other row still holding `input.login` case-insensitively.
    const conflicts = await tx
      .select({
        id: users.id,
        githubId: users.githubId,
        username: users.username,
      })
      .from(users)
      .where(
        and(
          usernameEqualsIgnoreCase(input.login),
          sql`${users.githubId} <> ${input.githubId}`,
        ),
      );

    const pendingSwaps: Array<{
      userId: string;
      desiredProfile: PublicGitHubProfile;
    }> = [];

    for (const conflict of conflicts) {
      invalidatedUsernames.add(conflict.username);
      invalidatedUserIds.add(conflict.id);
      publicProfileChanged = true;

      const conflictGitHub = resolvedConflictProfiles.get(conflict.githubId);
      if (conflictGitHub) {
        const desiredTaken = await tx
          .select({ id: users.id })
          .from(users)
          .where(
            and(
              usernameEqualsIgnoreCase(conflictGitHub.login),
              sql`${users.id} <> ${conflict.id}`,
            ),
          )
          .limit(1);

        if (desiredTaken.length === 0) {
          await tx
            .update(users)
            .set({
              username: conflictGitHub.login,
              displayName: conflictGitHub.name,
              avatarUrl: conflictGitHub.avatar_url,
              updatedAt: now,
            })
            .where(eq(users.id, conflict.id));
          await tx
            .delete(userPreviousUsernames)
            .where(
              eq(
                userPreviousUsernames.usernameLower,
                normalizeUsernameCacheKey(conflictGitHub.login),
              ),
            );
          invalidatedUsernames.add(conflictGitHub.login);
          continue;
        }

        // Two-way swap: `existingUser` currently holds `conflictGitHub.login`
        // and is about to move to `input.login`. Park `conflict` on a temporary
        // handle first, then finalize `conflict` onto `conflictGitHub.login`.
        if (existingUser && desiredTaken[0]?.id === existingUser.id) {
          pendingSwaps.push({
            userId: conflict.id,
            desiredProfile: conflictGitHub,
          });
        }
      }

      const fallbackUsername = await buildReleasedFallbackUsername(
        tx,
        conflict.githubId,
      );
      await tx
        .update(users)
        .set({
          username: fallbackUsername,
          updatedAt: new Date(0),
        })
        .where(eq(users.id, conflict.id));
    }

    // `input.login` is now an active username on `users`; clear any prior
    // redirect entry pointing that handle elsewhere.
    const removedPriorRedirect = await tx
      .delete(userPreviousUsernames)
      .where(eq(userPreviousUsernames.usernameLower, normalizedLogin))
      .returning({ username: userPreviousUsernames.username });
    if (removedPriorRedirect.length > 0) {
      invalidatedUsernames.add(input.login);
      publicProfileChanged = true;
    }

    let userRecord: SyncedUserRecord;
    let isNewUser = false;
    let previousUsername: string | null = null;
    let usernameChanged = false;

    if (existingUser) {
      previousUsername = existingUser.username;
      usernameChanged = existingUser.username !== input.login;
      const nextEmail =
        input.email !== undefined ? input.email : existingUser.email;

      if (
        existingUser.username !== input.login ||
        existingUser.displayName !== input.displayName ||
        existingUser.avatarUrl !== input.avatarUrl
      ) {
        publicProfileChanged = true;
        invalidatedUserIds.add(existingUser.id);
        invalidatedUsernames.add(existingUser.username);
        invalidatedUsernames.add(input.login);
      }

      await tx
        .update(users)
        .set({
          username: input.login,
          displayName: input.displayName,
          avatarUrl: input.avatarUrl,
          ...(input.email !== undefined ? { email: input.email } : {}),
          updatedAt: now,
        })
        .where(eq(users.id, existingUser.id));

      const previousNormalized = normalizeUsernameCacheKey(
        existingUser.username,
      );
      const claimedByPendingSwap = pendingSwaps.some(
        (swap) =>
          normalizeUsernameCacheKey(swap.desiredProfile.login) ===
          previousNormalized,
      );

      if (
        previousNormalized !== normalizedLogin &&
        !isSyntheticReleasedUsername(existingUser.username) &&
        !claimedByPendingSwap
      ) {
        await tx
          .insert(userPreviousUsernames)
          .values({
            usernameLower: previousNormalized,
            username: existingUser.username,
            userId: existingUser.id,
            changedAt: now,
          })
          .onConflictDoUpdate({
            target: userPreviousUsernames.usernameLower,
            set: {
              username: existingUser.username,
              userId: existingUser.id,
              changedAt: now,
            },
          });
      }

      userRecord = {
        id: existingUser.id,
        githubId: input.githubId,
        username: input.login,
        displayName: input.displayName,
        avatarUrl: input.avatarUrl,
        email: nextEmail,
      };
    } else {
      isNewUser = true;
      publicProfileChanged = true;
      invalidatedUsernames.add(input.login);

      const [inserted] = await tx
        .insert(users)
        .values({
          githubId: input.githubId,
          username: input.login,
          displayName: input.displayName,
          avatarUrl: input.avatarUrl,
          email: input.email ?? null,
        })
        .returning({ id: users.id });

      invalidatedUserIds.add(inserted.id);
      userRecord = {
        id: inserted.id,
        githubId: input.githubId,
        username: input.login,
        displayName: input.displayName,
        avatarUrl: input.avatarUrl,
        email: input.email ?? null,
      };
    }

    for (const swap of pendingSwaps) {
      await tx
        .update(users)
        .set({
          username: swap.desiredProfile.login,
          displayName: swap.desiredProfile.name,
          avatarUrl: swap.desiredProfile.avatar_url,
          updatedAt: now,
        })
        .where(eq(users.id, swap.userId));
      await tx
        .delete(userPreviousUsernames)
        .where(
          eq(
            userPreviousUsernames.usernameLower,
            normalizeUsernameCacheKey(swap.desiredProfile.login),
          ),
        );
      invalidatedUsernames.add(swap.desiredProfile.login);
    }

    return {
      user: userRecord,
      isNewUser,
      previousUsername,
      usernameChanged,
    };
  });

  if (!txResult) {
    return null;
  }

  if (publicProfileChanged || invalidatedUsernames.size > 0) {
    await invalidateUserIdentityCaches({
      usernames: invalidatedUsernames,
      userIds: invalidatedUserIds,
    });
  }

  return txResult;
}

/**
 * Upsert a user's GitHub-backed identity during OAuth login (`allowCreate: true`),
 * resolving recycled/swapped username collisions, recording previous usernames
 * for redirects, and invalidating stale caches.
 */
export async function upsertGitHubUserProfile(
  input: {
    githubId: number;
    login: string;
    displayName: string | null;
    avatarUrl: string;
    email?: string | null;
  },
  options: {
    fetchImpl?: FetchLike;
    now?: Date;
  } = {},
): Promise<UpsertGitHubUserResult> {
  const result = await persistGitHubUserProfile(
    {
      ...input,
      allowCreate: true,
    },
    options,
  );
  if (!result) {
    throw new Error("Expected upsertGitHubUserProfile to return a user row");
  }
  return result;
}

export type SyncGitHubUserByIdResult =
  | ({ status: "synced" } & UpsertGitHubUserResult)
  | { status: "not_found" }
  | { status: "unavailable"; statusCode?: number };

/**
 * Fetch the latest public GitHub profile for an existing Tokscale account
 * (`userId` + immutable `githubId`) and persist any changes without ever
 * recreating a concurrently deleted account.
 */
export async function syncGitHubUserById(
  userId: string,
  githubId: number,
  options: {
    fetchImpl?: FetchLike;
    now?: Date;
  } = {},
): Promise<SyncGitHubUserByIdResult> {
  const fetched = await fetchGitHubProfileById(githubId, options.fetchImpl);
  if (fetched.status === "not_found") {
    return { status: "not_found" };
  }
  if (fetched.status === "unavailable") {
    return { status: "unavailable", statusCode: fetched.statusCode };
  }

  const updated = await persistGitHubUserProfile(
    {
      expectedUserId: userId,
      allowCreate: false,
      githubId: fetched.user.id,
      login: fetched.user.login,
      displayName: fetched.user.name,
      avatarUrl: fetched.user.avatar_url,
    },
    options,
  );

  if (!updated) {
    return { status: "not_found" };
  }

  return {
    status: "synced",
    ...updated,
  };
}

/**
 * Opportunistically check whether a stale user's stored `username` still maps
 * to `githubId` on GitHub, syncing from `api.github.com/user/<githubId>` only
 * when a mismatch or missing handle is detected. Never throws, and records a
 * retry cooldown on failed/indeterminate probes so outages do not hammer GitHub.
 */
export async function maybeRefreshStaleGitHubUser(
  user: StaleCheckUser,
  options: {
    fetchImpl?: FetchLike;
    now?: Date;
    ttlMs?: number;
    allowInTest?: boolean;
  } = {},
): Promise<SyncedUserRecord | null> {
  if (process.env.NODE_ENV === "test" && !options.allowInTest) {
    return null;
  }

  const githubId = user.githubId;
  if (
    typeof githubId !== "number" ||
    !Number.isSafeInteger(githubId) ||
    githubId <= 0 ||
    !user.updatedAt
  ) {
    return null;
  }

  const updatedAtMs =
    user.updatedAt instanceof Date
      ? user.updatedAt.getTime()
      : new Date(user.updatedAt).getTime();
  if (!Number.isFinite(updatedAtMs)) {
    return null;
  }

  const now = options.now ?? new Date();
  const ttlMs = options.ttlMs ?? GITHUB_PROFILE_SYNC_TTL_MS;
  if (ttlMs > 0 && now.getTime() - updatedAtMs < ttlMs) {
    return null;
  }

  const retryUpdatedAt = new Date(
    now.getTime() - Math.max(0, ttlMs - GITHUB_PROFILE_RETRY_COOLDOWN_MS),
  );

  try {
    const probe = isSyntheticReleasedUsername(user.username)
      ? "stale"
      : await probeGitHubUsernameOwnership(
          user.username,
          githubId,
          options.fetchImpl,
        );

    if (probe === "current") {
      await db
        .update(users)
        .set({ updatedAt: now })
        .where(eq(users.id, user.id));
      return null;
    }

    if (probe === "stale") {
      const synced = await syncGitHubUserById(user.id, githubId, {
        fetchImpl: options.fetchImpl,
        now,
      });
      if (synced.status === "synced") {
        return synced.user;
      }
      await db
        .update(users)
        .set({
          updatedAt: synced.status === "not_found" ? now : retryUpdatedAt,
        })
        .where(eq(users.id, user.id));
      return null;
    }

    await db
      .update(users)
      .set({ updatedAt: retryUpdatedAt })
      .where(eq(users.id, user.id));
  } catch {
    // Stale refresh is best-effort and must never fail page/session/token loads.
  }

  return null;
}

/**
 * Background helper for callers that only hold `userId` (such as `POST /api/submit`'s
 * or `loadPublicProfileForPage`'s post-response `after()` hook).
 */
export async function maybeRefreshStaleGitHubUserById(
  userId: string,
  options: {
    fetchImpl?: FetchLike;
    now?: Date;
    ttlMs?: number;
    allowInTest?: boolean;
  } = {},
): Promise<SyncedUserRecord | null> {
  if (process.env.NODE_ENV === "test" && !options.allowInTest) {
    return null;
  }

  try {
    const rows = await db
      .select({
        id: users.id,
        githubId: users.githubId,
        username: users.username,
        displayName: users.displayName,
        avatarUrl: users.avatarUrl,
        updatedAt: users.updatedAt,
      })
      .from(users)
      .where(eq(users.id, userId))
      .limit(1);
    const user = rows[0];
    if (!user) return null;
    return await maybeRefreshStaleGitHubUser(user, options);
  } catch {
    return null;
  }
}
