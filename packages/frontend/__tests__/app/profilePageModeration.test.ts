import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

const loadPublicProfileForPage = vi.fn();
const loadPublicProfileDevicesForPage = vi.fn();
const getSession = vi.fn();
const getModerationNotice = vi.fn();

const notFound = vi.fn();
const permanentRedirect = vi.fn();
const redirect = vi.fn();

vi.mock("next/navigation", () => ({
  notFound,
  permanentRedirect,
  redirect,
}));

vi.mock("@/lib/publicProfileData", () => ({
  loadPublicProfileForPage,
  parseProfileWindow: (period?: string) => ({
    period: period ?? "all",
    customRange: null,
  }),
}));
vi.mock("@/lib/publicProfileDevices", () => ({ loadPublicProfileDevicesForPage }));
vi.mock("@/lib/auth/session", () => ({ getSession }));
vi.mock("@/lib/moderation/notice", () => ({ getModerationNotice }));
vi.mock("@/lib/seo/urls", () => ({ profileUrl: vi.fn() }));
vi.mock("../../src/app/u/[username]/ProfilePageClient", () => ({
  default: () => null,
}));

type ModuleExports = typeof import("../../src/app/u/[username]/page");

let ProfilePage: ModuleExports["default"];

const profileData = {
  user: {
    id: "profile-owner",
    username: "owner",
    displayName: null,
    avatarUrl: null,
    createdAt: "2026-01-01T00:00:00.000Z",
    rank: null,
  },
  stats: {
    totalTokens: 0,
    totalCost: 0,
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheWriteTokens: 0,
    submissionCount: 0,
    activeDays: 0,
    sessionCount: 0,
  },
  dateRange: { start: null, end: null },
  updatedAt: null,
  clients: [],
  models: [],
  contributions: [],
};

async function renderProfile() {
  return ProfilePage({
    params: Promise.resolve({ username: "owner" }),
    searchParams: Promise.resolve({}),
  });
}

beforeAll(async () => {
  ({ default: ProfilePage } = await import("../../src/app/u/[username]/page"));
});

beforeEach(() => {
  loadPublicProfileForPage.mockReset();
  loadPublicProfileDevicesForPage.mockReset();
  getSession.mockReset();
  getModerationNotice.mockReset();
  notFound.mockReset();
  permanentRedirect.mockReset();
  redirect.mockReset();

  loadPublicProfileForPage.mockResolvedValue({ kind: "data", data: profileData });
  loadPublicProfileDevicesForPage.mockResolvedValue([]);
});

describe("profile moderation notice delivery", () => {
  const notice = {
    tone: "pending" as const,
    title: "Withheld from the leaderboard",
    message: "This account is withheld from the leaderboard pending review.",
  };

  it("asks for the owner wording when the viewer owns the profile", async () => {
    getSession.mockResolvedValue({ id: "profile-owner" });
    getModerationNotice.mockResolvedValue(notice);

    const page = await renderProfile();

    expect(getModerationNotice).toHaveBeenCalledWith("profile-owner", "owner");
    expect(page.props.moderationNotice).toEqual(notice);
  });

  it("shows anonymous visitors the public wording", async () => {
    getSession.mockResolvedValue(null);
    getModerationNotice.mockResolvedValue(notice);

    const page = await renderProfile();

    expect(getModerationNotice).toHaveBeenCalledWith("profile-owner", "public");
    expect(page.props.moderationNotice).toEqual(notice);
  });

  it("shows a different authenticated user the public wording", async () => {
    getSession.mockResolvedValue({ id: "another-user" });
    getModerationNotice.mockResolvedValue(notice);

    const page = await renderProfile();

    expect(getModerationNotice).toHaveBeenCalledWith("profile-owner", "public");
    expect(page.props.moderationNotice).toEqual(notice);
  });

  it("falls back to the public wording when the session lookup fails", async () => {
    // Ownership could not be established, so the safe side is the wording that
    // does not address the reader as the account holder.
    getSession.mockRejectedValue(new Error("session store unavailable"));
    getModerationNotice.mockResolvedValue(notice);

    await renderProfile();

    expect(getModerationNotice).toHaveBeenCalledWith("profile-owner", "public");
  });

  it("forwards nothing when the account is not hidden", async () => {
    getSession.mockResolvedValue(null);
    getModerationNotice.mockResolvedValue(null);

    const page = await renderProfile();

    expect(page.props.moderationNotice).toBeNull();
  });

  it("preserves a moderation lookup failure for the owner's error boundary", async () => {
    getSession.mockResolvedValue({ id: "profile-owner" });
    getModerationNotice.mockRejectedValue(new Error("database unavailable"));

    await expect(renderProfile()).rejects.toThrow("database unavailable");
  });

  it("keeps a visitor's profile working when the moderation lookup fails", async () => {
    // This lookup now runs for every viewer, so letting it throw would turn one
    // unhealthy query into every profile page being down. A visitor loses the
    // banner and nothing else.
    getSession.mockResolvedValue({ id: "another-user" });
    getModerationNotice.mockRejectedValue(new Error("database unavailable"));

    const page = await renderProfile();

    expect(page.props.moderationNotice).toBeNull();
  });

  it("keeps an anonymous visitor's profile working when the moderation lookup fails", async () => {
    getSession.mockResolvedValue(null);
    getModerationNotice.mockRejectedValue(new Error("database unavailable"));

    const page = await renderProfile();

    expect(page.props.moderationNotice).toBeNull();
  });

  it("uses a permanent redirect when only the username casing differs", async () => {
    permanentRedirect.mockImplementationOnce(() => {
      throw new Error("NEXT_PERMANENT_REDIRECT");
    });
    loadPublicProfileForPage.mockResolvedValue({
      kind: "redirect",
      username: "owner",
      status: 308,
    });

    await expect(
      ProfilePage({
        params: Promise.resolve({ username: "Owner" }),
        searchParams: Promise.resolve({ period: "month" }),
      }),
    ).rejects.toThrow("NEXT_PERMANENT_REDIRECT");

    expect(permanentRedirect).toHaveBeenCalledWith("/u/owner?period=month");
    expect(redirect).not.toHaveBeenCalled();
  });

  it("uses a temporary redirect when a renamed GitHub handle resolves to its new owner username", async () => {
    redirect.mockImplementationOnce(() => {
      throw new Error("NEXT_TEMP_REDIRECT");
    });
    loadPublicProfileForPage.mockResolvedValue({
      kind: "redirect",
      username: "owner",
      status: 307,
    });

    await expect(
      ProfilePage({
        params: Promise.resolve({ username: "old-handle" }),
        searchParams: Promise.resolve({ period: "month" }),
      }),
    ).rejects.toThrow("NEXT_TEMP_REDIRECT");

    expect(redirect).toHaveBeenCalledWith("/u/owner?period=month");
    expect(loadPublicProfileForPage).toHaveBeenCalledTimes(1);
    expect(loadPublicProfileDevicesForPage).not.toHaveBeenCalled();
    expect(permanentRedirect).not.toHaveBeenCalled();
  });
});
