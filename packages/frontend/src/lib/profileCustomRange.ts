import { parseCustomDateRange } from "@/lib/leaderboard/dateRange";
import type { ReportDateRange } from "@/lib/reportingPeriods";

/**
 * Longest custom profile window, counting both ends. The usage chart and the
 * contribution calendar draw one cell per calendar day of the window.
 */
export const MAX_PROFILE_RANGE_DAYS = 370;

const DAY_MS = 24 * 60 * 60 * 1000;

export type ProfileCustomRangeResult =
  | { range: ReportDateRange; error: null }
  | { range: null; error: string | null };

/**
 * `from`/`to` to a custom profile window. Incomplete, impossible or reversed
 * dates give no error message; a span past the limit does.
 */
export function parseProfileCustomRange(
  from: string | null | undefined,
  to: string | null | undefined,
): ProfileCustomRangeResult {
  const parsed = parseCustomDateRange(from, to);
  if (!parsed) return { range: null, error: null };
  const days =
    (Date.parse(`${parsed.to}T00:00:00Z`) -
      Date.parse(`${parsed.from}T00:00:00Z`)) /
      DAY_MS +
    1;
  if (days > MAX_PROFILE_RANGE_DAYS) {
    return {
      range: null,
      error: `Choose a range of ${MAX_PROFILE_RANGE_DAYS} days or fewer.`,
    };
  }
  return { range: { start: parsed.from, end: parsed.to }, error: null };
}
