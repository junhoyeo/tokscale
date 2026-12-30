import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const mockState = vi.hoisted(() => {
  const getSessionFromRequest = vi.fn();
  const syncGitHubUserById = vi.fn();

  return {
    getSessionFromRequest,
    syncGitHubUserById,
    reset() {
      getSessionFromRequest.mockReset();
      syncGitHubUserById.mockReset();
    },
  };
});

vi.mock("@/lib/auth/requestSession", () => ({
  getSessionFromRequest: mockState.getSessionFromRequest,
}));

vi.mock("@/lib/auth/syncGitHubUser", () => ({
  syncGitHubUserById: mockState.syncGitHubUserById,
}));

type RouteExports = typeof import("../../src/app/api/settings/profile/sync/route");
let POST: RouteExports["POST"];

beforeAll(async () => {
  const route = await import("../../src/app/api/settings/profile/sync/route");
  POST = route.POST;
});

beforeEach(() => {
  mockState.reset();
});

describe("POST /api/settings/profile/sync", () => {
  it("returns 401 when unauthenticated", async () => {
    mockState.getSessionFromRequest.mockResolvedValue(null);

    const response = await POST(
      new Request("https://tokscale.ai/api/settings/profile/sync", {
        method: "POST",
      }),
    );

    expect(response.status).toBe(401);
    expect(mockState.getSessionFromRequest).toHaveBeenCalledWith(
      expect.any(Request),
      { allowAuthorizationHeader: false },
    );
  });

  it("returns 400 with fallbackAuthUrl when the session carries no githubId", async () => {
    mockState.getSessionFromRequest.mockResolvedValue({
      id: "user-1",
      username: "Jackson57279",
      displayName: "Jackson",
      avatarUrl: null,
      githubId: null,
    });

    const response = await POST(
      new Request("https://tokscale.ai/api/settings/profile/sync", {
        method: "POST",
      }),
    );

    expect(response.status).toBe(400);
    expect(mockState.syncGitHubUserById).not.toHaveBeenCalled();
    expect(await response.json()).toEqual({
      error: "GitHub session required",
      fallbackAuthUrl: "/api/auth/github?returnTo=/settings",
    });
  });

  it("syncs the signed-in user's GitHub profile by userId and immutable githubId", async () => {
    mockState.getSessionFromRequest.mockResolvedValue({
      id: "user-1",
      username: "Jackson57279",
      displayName: "Jackson",
      avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
      githubId: 181460144,
    });
    mockState.syncGitHubUserById.mockResolvedValue({
      status: "synced",
      user: {
        id: "user-1",
        githubId: 181460144,
        username: "Freakyskittle",
        displayName: "Jackson",
        avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
        email: "jackson@example.com",
      },
      isNewUser: false,
      previousUsername: "Jackson57279",
      usernameChanged: true,
    });

    const response = await POST(
      new Request("https://tokscale.ai/api/settings/profile/sync", {
        method: "POST",
      }),
    );

    expect(response.status).toBe(200);
    expect(mockState.syncGitHubUserById).toHaveBeenCalledWith(
      "user-1",
      181460144,
    );
    expect(await response.json()).toEqual({
      user: {
        id: "user-1",
        username: "Freakyskittle",
        displayName: "Jackson",
        avatarUrl: "https://avatars.githubusercontent.com/u/181460144?v=4",
        email: "jackson@example.com",
      },
      previousUsername: "Jackson57279",
      usernameChanged: true,
    });
  });

  it("returns 404 when the GitHub or Tokscale account no longer exists", async () => {
    mockState.getSessionFromRequest.mockResolvedValue({
      id: "user-1",
      username: "Jackson57279",
      displayName: "Jackson",
      avatarUrl: null,
      githubId: 181460144,
    });
    mockState.syncGitHubUserById.mockResolvedValue({
      status: "not_found",
    });

    const response = await POST(
      new Request("https://tokscale.ai/api/settings/profile/sync", {
        method: "POST",
      }),
    );

    expect(response.status).toBe(404);
    expect(await response.json()).toEqual({
      error: "GitHub account was not found",
    });
  });

  it("returns 503 with an OAuth fallback URL when public GitHub API sync is rate-limited", async () => {
    mockState.getSessionFromRequest.mockResolvedValue({
      id: "user-1",
      username: "Jackson57279",
      displayName: "Jackson",
      avatarUrl: null,
      githubId: 181460144,
    });
    mockState.syncGitHubUserById.mockResolvedValue({
      status: "unavailable",
      statusCode: 403,
    });

    const response = await POST(
      new Request("https://tokscale.ai/api/settings/profile/sync", {
        method: "POST",
      }),
    );

    expect(response.status).toBe(503);
    expect(await response.json()).toEqual({
      error: "GitHub profile sync is temporarily unavailable",
      fallbackAuthUrl: "/api/auth/github?returnTo=/settings",
    });
  });

  it("returns 500 when profile persistence throws unexpectedly", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    mockState.getSessionFromRequest.mockResolvedValue({
      id: "user-1",
      username: "Jackson57279",
      displayName: "Jackson",
      avatarUrl: null,
      githubId: 181460144,
    });
    mockState.syncGitHubUserById.mockRejectedValue(
      new Error("database connection lost"),
    );

    const response = await POST(
      new Request("https://tokscale.ai/api/settings/profile/sync", {
        method: "POST",
      }),
    );

    expect(response.status).toBe(500);
    expect(await response.json()).toEqual({
      error: "Failed to sync profile from GitHub",
    });
    errorSpy.mockRestore();
  });
});
