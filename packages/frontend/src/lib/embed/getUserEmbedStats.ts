import { getProfileDateRange, type ReportDateRange } from "@/lib/reportingPeriods";
import { unstable_cache } from "next/cache";
import { db, submissions, dailyBreakdown } from "@/lib/db";
import { normalizeUsernameCacheKey } from "@/lib/db/usernameLookup";
import { resolvePublicUsernameOwner } from "@/lib/db/previousUsernames";
import { eq, sql, and, gte, lte } from "drizzle-orm";
import {
  getContributionIntensity,
  getContributionWindow,
  getEmbedPeriodDateRange,
  type EmbedPeriod,
  type EmbedPeriodDateRange,
} from "./embedShared";

export type EmbedSortBy = "tokens" | "cost";

export interface EmbedContributionDay {
  date: string;
  totalTokens: number;
  totalCost: number;
  intensity: 0 | 1 | 2 | 3 | 4;
}

export interface UserEmbedStats {
  period: EmbedPeriod;
  dateRange: EmbedPeriodDateRange | null;
  rankDateRange?: ReportDateRange | null;
  user: {
    id: string;
    username: string;
    displayName: string | null;
    avatarUrl: string | null;
  };
  stats: {
    totalTokens: number;
    totalCost: number;
    submissionCount: number;
    rank: number | null;
    /** Total number of ranked users, for rendering "rank N of total". */
    rankTotal?: number | null;
    updatedAt: string | null;
    /** True once any accepted submission carried a backfill provenance tag. */
    hasBackfill: boolean;
  };
}

async function fetchUserEmbedStats(
  userId: string,
  sortBy: EmbedSortBy,
  period: EmbedPeriod,
  now: Date,
): Promise<Omit<UserEmbedStats, "user">> {
  const [result] = await db
    .select({
      totalTokens: submissions.totalTokens,
      totalCost: submissions.totalCost,
      submissionCount: submissions.submitCount,
      latestDate: submissions.dateEnd,
      updatedAt: submissions.updatedAt,
      hasBackfill: submissions.hasBackfill,
    })
    .from(submissions)
    .where(eq(submissions.userId, userId))
    .limit(1);

  let rank: number | null = null;
  let rankTotal: number | null = null;
  const dateRange = getEmbedPeriodDateRange(
    period,
    result?.latestDate ?? null,
    now,
  );
  const rankDateRange = getProfileDateRange(period, now);

  let totalTokens = Number(result?.totalTokens) || 0;
  let totalCost = Number(result?.totalCost) || 0;

  if (dateRange) {
    const periodResult = await db.execute<{
      totalTokens: number;
      totalCost: number;
    }>(sql`
      SELECT
        COALESCE(SUM(d.tokens), 0) AS "totalTokens",
        COALESCE(SUM(CAST(d.cost AS DECIMAL(18,4))), 0) AS "totalCost"
      FROM daily_breakdown d
      INNER JOIN submissions s ON d.submission_id = s.id
      WHERE s.user_id = ${userId}
        AND d.date >= ${dateRange.start}
        AND d.date <= ${dateRange.end}
    `);
    const periodRow = periodResult[0];
    totalTokens = Number(periodRow?.totalTokens) || 0;
    totalCost = Number(periodRow?.totalCost) || 0;
  }

  const rankingValue = sortBy === "cost" ? totalCost : totalTokens;

  if (rankDateRange || rankingValue > 0) {
    // Both the rank and the "of N" denominator count rankable users only, so a
    // hidden account neither holds a position nor inflates the total. A hidden
    // user is absent from the CTE, so this returns no row and rank stays null.
    //
    // The finite window ranks the way the leaderboard's period tab does —
    // sequential ROW_NUMBER with the same tie-breakers — so two users on the
    // same total read the same distinct positions on both surfaces. The
    // lifetime window keeps shared RANK to match the all-time tab.
    const rankResult = rankDateRange
      ? await db.execute<{ rank: number; total: number }>(sql`
          WITH rankable AS (
            SELECT
              s.user_id,
              u.username,
              SUM(d.tokens) AS total_tokens,
              SUM(CAST(d.cost AS DECIMAL(18,4))) AS total_cost
            FROM daily_breakdown d
            INNER JOIN submissions s ON d.submission_id = s.id
            INNER JOIN users u ON u.id = s.user_id
            WHERE u.leaderboard_hidden = false
              AND d.date >= ${rankDateRange.start}
              AND d.date <= ${rankDateRange.end}
            GROUP BY s.user_id, u.username
          ),
          ranked AS (
            SELECT
              user_id,
              ROW_NUMBER() OVER (
                ORDER BY
                  ${
                    sortBy === "cost"
                      ? sql`total_cost DESC, total_tokens DESC`
                      : sql`total_tokens DESC, total_cost DESC`
                  }, LOWER(username) ASC, user_id ASC
              ) AS rank
            FROM rankable
          )
          SELECT rank, (SELECT COUNT(*)::int FROM rankable) AS total
          FROM ranked WHERE user_id = ${userId}
        `)
      : await db.execute<{ rank: number; total: number }>(sql`
          WITH rankable AS (
            SELECT s.*
            FROM submissions s
            JOIN users u ON u.id = s.user_id
            WHERE u.leaderboard_hidden = false
          ),
          ranked AS (
            SELECT
              user_id,
              RANK() OVER (
                ORDER BY
                  ${
                    sortBy === "cost"
                      ? sql`CAST(total_cost AS DECIMAL(18,4)) DESC`
                      : sql`total_tokens DESC`
                  }
              ) AS rank
            FROM rankable
          )
          SELECT rank, (SELECT COUNT(*)::int FROM rankable) AS total
          FROM ranked WHERE user_id = ${userId}
        `);

    const rankRow = (
      rankResult as unknown as { rank: number; total: number }[]
    )[0];
    // Coerced because RANK()/ROW_NUMBER() are Postgres bigints, which
    // postgres-js hands back as strings. Number(undefined) is NaN and falls
    // through to null, so a missing row behaves as before.
    rank = Number(rankRow?.rank) || null;
    rankTotal = Number(rankRow?.total) || null;
  }

  return {
    period,
    dateRange,
    rankDateRange,
    stats: {
      totalTokens,
      totalCost,
      submissionCount: Number(result?.submissionCount) || 0,
      rank,
      rankTotal,
      updatedAt: result?.updatedAt?.toISOString() || null,
      hasBackfill: Boolean(result?.hasBackfill),
    },
  };
}

export async function getUserEmbedStats(
  username: string,
  sortBy: EmbedSortBy = "tokens",
  period: EmbedPeriod = "all",
): Promise<UserEmbedStats | null> {
  const owner = await resolvePublicUsernameOwner(db, username);
  if (!owner) return null;

  const { id, username: canonicalUsername, displayName, avatarUrl } = owner;
  const usernameCacheKey = normalizeUsernameCacheKey(canonicalUsername);
  const now = new Date();
  const utcDateKey = period === "all" ? "all" : now.toISOString().slice(0, 10);

  const stats = await unstable_cache(
    () => fetchUserEmbedStats(id, sortBy, period, now),
    ["embed-user", id, usernameCacheKey, sortBy, period, utcDateKey],
    {
      tags: [
        "leaderboard",
        `user:${usernameCacheKey}`,
        `embed-user:${usernameCacheKey}`,
        `embed-user:${usernameCacheKey}:${sortBy}`,
        `embed-user:${usernameCacheKey}:${sortBy}:${period}`,
      ],
      revalidate: 60,
    },
  )();
  return {
    ...stats,
    user: { id, username: canonicalUsername, displayName, avatarUrl },
  };
}

async function fetchUserEmbedContributions(
  userId: string,
  dateRange: EmbedPeriodDateRange | null,
): Promise<EmbedContributionDay[]> {
  let cutoff: string;
  if (dateRange) {
    cutoff = dateRange.start;
  } else {
    // Use UTC-based date and include a 7-day buffer before "one year ago"
    // so that all dates visible in the first week of the contribution grid are included.
    const today = new Date();
    const cutoffDate = new Date(
      Date.UTC(
        today.getUTCFullYear() - 1,
        today.getUTCMonth(),
        today.getUTCDate(),
      ),
    );
    cutoffDate.setUTCDate(cutoffDate.getUTCDate() - 7);
    cutoff = cutoffDate.toISOString().split("T")[0];
  }

  const contributionFilter = dateRange
    ? and(
        eq(submissions.userId, userId),
        gte(dailyBreakdown.date, dateRange.start),
        lte(dailyBreakdown.date, dateRange.end),
      )
    : and(eq(submissions.userId, userId), gte(dailyBreakdown.date, cutoff));

  const rows = await db
    .select({
      date: dailyBreakdown.date,
      tokens: sql<number>`sum(${dailyBreakdown.tokens})`.as("tokens"),
      cost: sql<number>`sum(${dailyBreakdown.cost})`.as("cost"),
    })
    .from(dailyBreakdown)
    .innerJoin(submissions, eq(dailyBreakdown.submissionId, submissions.id))
    .where(contributionFilter)
    .groupBy(dailyBreakdown.date)
    .orderBy(dailyBreakdown.date);

  if (rows.length === 0) return [];

  const contributions: EmbedContributionDay[] = rows.map((row) => ({
    date: row.date,
    totalTokens: Number(row.tokens) || 0,
    totalCost: Number(row.cost) || 0,
    intensity: 0,
  }));
  const referenceDate = dateRange
    ? new Date(`${dateRange.end}T00:00:00.000Z`)
    : new Date();
  const contributionWindow = getContributionWindow(
    contributions,
    referenceDate,
  );
  const scopedDates = new Set(contributionWindow.days.map(({ date }) => date));
  const maxTokens = Math.max(
    0,
    ...contributionWindow.days.map(({ totalTokens }) =>
      Math.max(0, totalTokens),
    ),
  );

  return contributions.map((contribution) => ({
    ...contribution,
    intensity: scopedDates.has(contribution.date)
      ? getContributionIntensity(contribution.totalTokens, maxTokens)
      : 0,
  }));
}

export function getUserEmbedContributions(
  owner: Pick<UserEmbedStats["user"], "id" | "username">,
  dateRange: EmbedPeriodDateRange | null = null,
): Promise<EmbedContributionDay[]> {
  const usernameCacheKey = normalizeUsernameCacheKey(owner.username);
  const rangeKey = dateRange
    ? `${dateRange.start}:${dateRange.end}`
    : "all";

  return unstable_cache(
    () => fetchUserEmbedContributions(owner.id, dateRange),
    ["embed-contrib", owner.id, usernameCacheKey, rangeKey],
    {
      tags: [
        `user:${usernameCacheKey}`,
        `embed-contrib:${usernameCacheKey}`,
        `embed-contrib:${usernameCacheKey}:${rangeKey}`,
      ],
      revalidate: 60,
    },
  )();
}
