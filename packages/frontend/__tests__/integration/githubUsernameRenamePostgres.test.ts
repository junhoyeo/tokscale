import { randomUUID } from "node:crypto";
import { NextRequest } from "next/server";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { eq, inArray } from "drizzle-orm";

vi.mock("next/cache", () => ({
  revalidateTag: vi.fn(),
  revalidatePath: vi.fn(),
  unstable_cache: (fn: (...args: unknown[]) => unknown) => fn,
}));

import { db, userPreviousUsernames, users } from "@/lib/db";
import {
  syncGitHubUserById,
  upsertGitHubUserProfile,
} from "@/lib/auth/syncGitHubUser";
import { getPublicProfileResponse } from "@/lib/publicProfileData";
import { getPublicProfileDevicesResponse } from "@/lib/publicProfileDevices";
import { GET as getUserGroups } from "@/app/api/users/[username]/groups/route";
import { GET as getBadgeSvg } from "@/app/api/badge/[username]/svg/route";
import { getUserEmbedStats } from "@/lib/embed/getUserEmbedStats";

const runIntegration =
  Boolean(process.env.DATABASE_URL) &&
  process.env.GITHUB_USERNAME_RENAME_DB_INTEGRATION === "1";

(runIntegration ? describe : describe.skip)(
  "GitHub username rename PostgreSQL integration",
  () => {
    const suffix = randomUUID().replace(/-/g, "").slice(0, 8);
    const githubBase = 1_800_000_000 + Math.floor(Math.random() * 50_000_000);
    const createdGithubIds = [
      githubBase + 1,
      githubBase + 2,
      githubBase + 3,
      githubBase + 4,
      githubBase + 5,
    ];

    beforeAll(async () => {
      await db
        .delete(users)
        .where(inArray(users.githubId, createdGithubIds));
    });

    afterAll(async () => {
      await db
        .delete(users)
        .where(inArray(users.githubId, createdGithubIds));
    });

    it("records previous usernames on rename (including gh-<digits> handles), 307-redirects old profile/devices/groups/badge URLs, and 308-redirects case mismatches", async () => {
      const oldHandle = `gh-${githubBase + 1}`;
      const newHandle = `NewUser-${suffix}`;
      const ghId = createdGithubIds[0];

      const initial = await upsertGitHubUserProfile({
        githubId: ghId,
        login: oldHandle,
        displayName: "Jackson",
        avatarUrl: `https://avatars.githubusercontent.com/u/${ghId}?v=4`,
        email: "jackson@example.com",
      });
      expect(initial.isNewUser).toBe(true);
      expect(initial.user.username).toBe(oldHandle);

      const renamed = await upsertGitHubUserProfile({
        githubId: ghId,
        login: newHandle,
        displayName: "Jackson",
        avatarUrl: `https://avatars.githubusercontent.com/u/${ghId}?v=4`,
      });
      expect(renamed.isNewUser).toBe(false);
      expect(renamed.usernameChanged).toBe(true);
      expect(renamed.previousUsername).toBe(oldHandle);
      expect(renamed.user.email).toBe("jackson@example.com");

      // Old handle 307-redirects to new canonical handle, preserving period query.
      const oldProfileRes = await getPublicProfileResponse(
        new Request(
          `https://tokscale.ai/api/users/${oldHandle}?period=month`,
        ),
        { params: Promise.resolve({ username: oldHandle }) },
      );
      expect(oldProfileRes.status).toBe(307);
      expect(oldProfileRes.headers.get("location")).toBe(
        `https://tokscale.ai/api/users/${newHandle}?period=month`,
      );

      // Devices, groups, and badge routes also issue 307 redirects on renamed handles.
      const oldDevicesRes = await getPublicProfileDevicesResponse(
        new Request(`https://tokscale.ai/api/users/${oldHandle}/devices`),
        { params: Promise.resolve({ username: oldHandle }) },
      );
      expect(oldDevicesRes.status).toBe(307);
      expect(oldDevicesRes.headers.get("location")).toBe(
        `https://tokscale.ai/api/users/${newHandle}/devices`,
      );

      const oldGroupsRes = await getUserGroups(
        new Request(`https://tokscale.ai/api/users/${oldHandle}/groups`),
        { params: Promise.resolve({ username: oldHandle }) },
      );
      expect(oldGroupsRes.status).toBe(307);
      expect(oldGroupsRes.headers.get("location")).toBe(
        `https://tokscale.ai/api/users/${newHandle}/groups`,
      );

      const oldBadgeRes = await getBadgeSvg(
        new NextRequest(`https://tokscale.ai/api/badge/${oldHandle}/svg?metric=cost`),
        { params: Promise.resolve({ username: oldHandle }) },
      );
      expect(oldBadgeRes.status).toBe(307);
      expect(oldBadgeRes.headers.get("location")).toBe(
        `https://tokscale.ai/api/badge/${newHandle}/svg?metric=cost`,
      );

      // Case mismatch on current handle 308-redirects permanently.
      const lowerNewHandle = newHandle.toLowerCase();
      const caseRes = await getPublicProfileResponse(
        new Request(`https://tokscale.ai/api/users/${lowerNewHandle}`),
        { params: Promise.resolve({ username: lowerNewHandle }) },
      );
      expect(caseRes.status).toBe(308);
      expect(caseRes.headers.get("location")).toBe(
        `https://tokscale.ai/api/users/${newHandle}`,
      );

      // Embed stats lookup via previous username resolves the canonical user.
      const embedStats = await getUserEmbedStats(oldHandle);
      expect(embedStats?.user.username).toBe(newHandle);

      // If a brand-new GitHub account later registers the released oldHandle,
      // the new account claims oldHandle and clears the stale redirect.
      const claimantGhId = createdGithubIds[1];
      const claimant = await upsertGitHubUserProfile({
        githubId: claimantGhId,
        login: oldHandle,
        displayName: "New Owner",
        avatarUrl: `https://avatars.githubusercontent.com/u/${claimantGhId}?v=4`,
      });
      expect(claimant.isNewUser).toBe(true);

      const remainingAlias = await db
        .select()
        .from(userPreviousUsernames)
        .where(
          eq(userPreviousUsernames.usernameLower, oldHandle.toLowerCase()),
        );
      expect(remainingAlias).toHaveLength(0);

      const claimantProfileRes = await getPublicProfileResponse(
        new Request(`https://tokscale.ai/api/users/${oldHandle}`),
        { params: Promise.resolve({ username: oldHandle }) },
      );
      expect(claimantProfileRes.status).toBe(200);
      const claimantProfileBody = await claimantProfileRes.json();
      expect(claimantProfileBody.user.username).toBe(oldHandle);
      expect(claimantProfileBody.user.displayName).toBe("New Owner");
    });

    it("heals two-way username swaps without unique constraint errors", async () => {
      const handleA = `SwapA-${suffix}`;
      const handleB = `SwapB-${suffix}`;
      const ghIdA = createdGithubIds[2];
      const ghIdB = createdGithubIds[3];

      await upsertGitHubUserProfile({
        githubId: ghIdA,
        login: handleA,
        displayName: "User A",
        avatarUrl: `https://avatars.githubusercontent.com/u/${ghIdA}?v=4`,
      });
      await upsertGitHubUserProfile({
        githubId: ghIdB,
        login: handleB,
        displayName: "User B",
        avatarUrl: `https://avatars.githubusercontent.com/u/${ghIdB}?v=4`,
      });

      const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.endsWith(`/user/${ghIdB}`)) {
          return new Response(
            JSON.stringify({
              id: ghIdB,
              login: handleA,
              name: "User B",
              avatar_url: `https://avatars.githubusercontent.com/u/${ghIdB}?v=4`,
            }),
            { status: 200 },
          );
        }
        return new Response("not found", { status: 404 });
      });

      const swapped = await upsertGitHubUserProfile(
        {
          githubId: ghIdA,
          login: handleB,
          displayName: "User A",
          avatarUrl: `https://avatars.githubusercontent.com/u/${ghIdA}?v=4`,
        },
        { fetchImpl: mockFetch as unknown as typeof fetch },
      );
      expect(swapped.user.username).toBe(handleB);

      const rows = await db
        .select({ githubId: users.githubId, username: users.username })
        .from(users)
        .where(inArray(users.githubId, [ghIdA, ghIdB]));
      const byGhId = new Map(rows.map((r) => [r.githubId, r.username]));
      expect(byGhId.get(ghIdA)).toBe(handleB);
      expect(byGhId.get(ghIdB)).toBe(handleA);
    });

    it("does not recreate an account when syncGitHubUserById races with account deletion", async () => {
      const deletedGhId = createdGithubIds[4];
      const deletedUserId = randomUUID();
      const mockFetch = vi.fn(
        async () =>
          new Response(
            JSON.stringify({
              id: deletedGhId,
              login: `Deleted-${suffix}`,
              name: "Deleted User",
              avatar_url: `https://avatars.githubusercontent.com/u/${deletedGhId}?v=4`,
            }),
            { status: 200 },
          ),
      );

      const result = await syncGitHubUserById(deletedUserId, deletedGhId, {
        fetchImpl: mockFetch as unknown as typeof fetch,
      });
      expect(result).toEqual({ status: "not_found" });

      const rows = await db
        .select({ id: users.id })
        .from(users)
        .where(eq(users.githubId, deletedGhId));
      expect(rows).toHaveLength(0);
    });
  },
);
