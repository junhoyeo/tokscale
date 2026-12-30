import type { Metadata } from 'next';
import { notFound, permanentRedirect, redirect } from 'next/navigation';
import { loadPublicProfileDevicesForPage } from '@/lib/publicProfileDevices';
import { loadPublicProfileForPage, parseProfileWindow } from '@/lib/publicProfileData';
import { profileUrl } from '@/lib/seo/urls';
import { getSession } from '@/lib/auth/session';
import { getModerationNotice } from '@/lib/moderation/notice';
import ProfilePageClient, { type ProfileData } from './ProfilePageClient';
import { profilePeriodSearch } from '@/lib/reportingPeriods';
import { TOKSCALE_X_HANDLE } from '@/lib/community';

function firstParam(value: string | string[] | undefined): string | undefined {
  return Array.isArray(value) ? value[0] : value;
}

export async function generateMetadata({ params }: { params: Promise<{ username: string }> }): Promise<Metadata> {
  const { username } = await params;
  return {
    title: `@${username} - Token Usage | Tokscale`,
    description: `View ${username}'s AI token usage statistics and cost breakdown on Tokscale`,
    // ?period=all|week|month all render this same profile over a different
    // window, so they consolidate onto the bare URL. Safe to build from the
    // request param: a non-canonical casing permanent-redirects below rather
    // than rendering, so this only ever runs for the canonical spelling.
    alternates: {
      canonical: profileUrl(username),
    },
    // No `images` on either block: opengraph-image.tsx in this directory
    // supplies a card rendered from this user's real numbers. Setting an
    // explicit images array here would override it with the generic
    // site-wide PNG, which is what every profile used to share.
    openGraph: {
      title: `@${username}'s Token Usage | Tokscale`,
      description: `AI token usage statistics for ${username} on Tokscale`,
      type: 'profile',
      url: profileUrl(username),
      siteName: 'Tokscale',
    },
    twitter: {
      card: 'summary_large_image',
      site: TOKSCALE_X_HANDLE,
      title: `@${username}'s Token Usage | Tokscale`,
    },
  };
}

export default async function ProfilePage({
  params,
  searchParams,
}: {
  params: Promise<{ username: string }>;
  searchParams: Promise<Record<string, string | string[] | undefined>>;
}) {
  const { username } = await params;
  const resolvedSearchParams = await searchParams;
  const { period, customRange } = parseProfileWindow(
    firstParam(resolvedSearchParams.period),
    firstParam(resolvedSearchParams.from),
    firstParam(resolvedSearchParams.to),
  );
  const result = await loadPublicProfileForPage(username, period, customRange);
  if (result.kind === "redirect") {
    const target = `/u/${encodeURIComponent(result.username)}${profilePeriodSearch(period, customRange)}`;
    if (result.status === 308) permanentRedirect(target);
    redirect(target);
  }
  if (result.kind !== "data") notFound();
  const data = result.data as ProfileData;

  // Fetched outside the cached public payload: publicProfileData is
  // unstable_cache'd and also backs /api/users/<username>, so carrying
  // moderation state in it would publish the decision through the JSON API as
  // a side effect of putting it on the page.
  //
  // Shown to everyone, but worded by audience. A failed session lookup means we
  // could not establish ownership, so it falls through to the public wording
  // rather than showing a stranger copy that addresses them as the owner.
  //
  // Now that this runs for every viewer and not just the owner, a database
  // hiccup here would take down every profile page rather than one. A visitor
  // loses only the banner and still gets a working profile; the owner keeps
  // the error, because someone who cannot see why their account is missing
  // from the leaderboard is the one person the failure actually matters to.
  const [session, devices] = await Promise.all([
    getSession().catch(() => null),
    // Optional enrichment, using the same UUID as the profile payload.
    loadPublicProfileDevicesForPage(data.user).catch(() => []),
  ]);
  const isOwner = Boolean(session && data.user?.id && session.id === data.user.id);
  const moderationNotice = data.user?.id
    ? await getModerationNotice(data.user.id, isOwner ? "owner" : "public").catch((error) => {
        if (isOwner) throw error;
        return null;
      })
    : null;

  return (
    <ProfilePageClient
      initialData={data}
      initialDevices={devices}
      username={username}
      moderationNotice={moderationNotice}
    />
  );
}
