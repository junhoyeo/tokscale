import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const mockState = vi.hoisted(() => {
  const cookieStore = {
    get: vi.fn(),
    set: vi.fn(),
    delete: vi.fn(),
  };
  const cookies = vi.fn(async () => cookieStore);
  const getAuthorizationUrl = vi.fn(() => "https://github.com/login/oauth/authorize");
  const exchangeCodeForToken = vi.fn(async () => "access-token");
  const getGitHubUser = vi.fn(async () => ({
    id: 123,
    login: "alice",
    name: "Alice",
    avatar_url: "https://avatars.example/alice.png",
    email: "alice@example.com",
  }));
  const getGitHubUserEmail = vi.fn(async () => "alice@example.com");
  const createSession = vi.fn(async () => "session-token");
  const setSessionCookie = vi.fn(async () => undefined);
  const generateRandomString = vi.fn(() => "state-token");

  const upsertGitHubUserProfile = vi.fn(async () => ({
    user: {
      id: "user-1",
      githubId: 123,
      username: "alice",
      displayName: "Alice",
      avatarUrl: "https://avatars.example/alice.png",
      email: "alice@example.com",
    },
    isNewUser: false,
    previousUsername: "alice",
    usernameChanged: false,
  }));

  return {
    cookieStore,
    cookies,
    getAuthorizationUrl,
    exchangeCodeForToken,
    getGitHubUser,
    getGitHubUserEmail,
    createSession,
    setSessionCookie,
    generateRandomString,
    upsertGitHubUserProfile,
    reset() {
      cookieStore.get.mockReset();
      cookieStore.set.mockReset();
      cookieStore.delete.mockReset();
      cookies.mockClear();
      getAuthorizationUrl.mockClear();
      exchangeCodeForToken.mockClear();
      getGitHubUser.mockClear();
      getGitHubUserEmail.mockClear();
      createSession.mockClear();
      setSessionCookie.mockClear();
      generateRandomString.mockClear();
      upsertGitHubUserProfile.mockClear();
      upsertGitHubUserProfile.mockResolvedValue({
        user: {
          id: "user-1",
          githubId: 123,
          username: "alice",
          displayName: "Alice",
          avatarUrl: "https://avatars.example/alice.png",
          email: "alice@example.com",
        },
        isNewUser: false,
        previousUsername: "alice",
        usernameChanged: false,
      });
    },
  };
});

vi.mock("next/headers", () => ({
  cookies: mockState.cookies,
}));

vi.mock("@/lib/auth/github", () => ({
  getAuthorizationUrl: mockState.getAuthorizationUrl,
  exchangeCodeForToken: mockState.exchangeCodeForToken,
  getGitHubUser: mockState.getGitHubUser,
  getGitHubUserEmail: mockState.getGitHubUserEmail,
}));

vi.mock("@/lib/auth/session", () => ({
  createSession: mockState.createSession,
  setSessionCookie: mockState.setSessionCookie,
}));

vi.mock("@/lib/auth/utils", () => ({
  generateRandomString: mockState.generateRandomString,
}));

vi.mock("@/lib/auth/syncGitHubUser", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../src/lib/auth/syncGitHubUser")>()),
  upsertGitHubUserProfile: mockState.upsertGitHubUserProfile,
}));

type StartRouteExports = typeof import("../../src/app/api/auth/github/route");
type CallbackRouteExports = typeof import("../../src/app/api/auth/github/callback/route");

let startGET: StartRouteExports["GET"];
let callbackGET: CallbackRouteExports["GET"];

beforeAll(async () => {
  const [startRoute, callbackRoute] = await Promise.all([
    import("../../src/app/api/auth/github/route"),
    import("../../src/app/api/auth/github/callback/route"),
  ]);
  startGET = startRoute.GET;
  callbackGET = callbackRoute.GET;
});

beforeEach(() => {
  mockState.reset();
  process.env.APP_URL = "https://tokscale.ai";
});

describe("GitHub OAuth returnTo safety", () => {
  it.each([
    ["/settings", "/settings"],
    ["/device?code=abc", "/device?code=abc"],
    ["https://evil.test/path", "/leaderboard"],
    ["//evil.test/path", "/leaderboard"],
    ["@evil.test/path", "/leaderboard"],
    ["\\evil.test\\path", "/leaderboard"],
    ["%2f%2fevil.test/path", "/leaderboard"],
    ["%5cevil.test%5cpath", "/leaderboard"],
  ])("stores safe returnTo value for %s", async (returnTo, expected) => {
    await startGET(
      new Request(
        `https://tokscale.ai/api/auth/github?returnTo=${encodeURIComponent(returnTo)}`
      )
    );

    expect(mockState.cookieStore.set).toHaveBeenCalledTimes(1);
    const [, rawValue] = mockState.cookieStore.set.mock.calls[0];
    expect(JSON.parse(rawValue)).toMatchObject({
      state: "state-token",
      returnTo: expected,
    });
  });

  it.each([
    ["@evil.test/path"],
    ["https://evil.test/path"],
    ["//evil.test/path"],
    ["\\evil.test\\path"],
    ["%2f%2fevil.test/path"],
    ["/%5cevil.test"],
  ])("falls back when callback cookie returnTo is unsafe: %s", async (returnTo) => {
    mockState.cookieStore.get.mockReturnValue({
      value: JSON.stringify({ state: "state-token", returnTo }),
    });

    const response = await callbackGET(
      new Request(
        "https://tokscale.ai/api/auth/github/callback?code=ok&state=state-token"
      )
    );

    expect(response.headers.get("location")).toBe("https://tokscale.ai/leaderboard");
  });

  it("redirects to a safe same-origin relative callback returnTo", async () => {
    mockState.cookieStore.get.mockReturnValue({
      value: JSON.stringify({ state: "state-token", returnTo: "/device?code=abc" }),
    });

    const response = await callbackGET(
      new Request(
        "https://tokscale.ai/api/auth/github/callback?code=ok&state=state-token"
      )
    );

    expect(response.headers.get("location")).toBe(
      "https://tokscale.ai/device?code=abc"
    );
  });

  it("rewrites a profile returnTo path when OAuth sync detects a GitHub username rename", async () => {
    mockState.upsertGitHubUserProfile.mockResolvedValueOnce({
      user: {
        id: "user-1",
        githubId: 123,
        username: "Freakyskittle",
        displayName: "Jackson",
        avatarUrl: "https://avatars.example/123.png",
        email: "jackson@example.com",
      },
      isNewUser: false,
      previousUsername: "Jackson57279",
      usernameChanged: true,
    });
    mockState.cookieStore.get.mockReturnValue({
      value: JSON.stringify({
        state: "state-token",
        returnTo: "/u/Jackson57279?period=month",
      }),
    });

    const response = await callbackGET(
      new Request(
        "https://tokscale.ai/api/auth/github/callback?code=ok&state=state-token"
      )
    );

    expect(response.headers.get("location")).toBe(
      "https://tokscale.ai/u/Freakyskittle?period=month"
    );
  });
});
