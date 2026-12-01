import { describe, expect, it } from "vitest";
import {
  MAX_PROFILE_RANGE_DAYS,
  parseProfileCustomRange,
} from "@/lib/profileCustomRange";
import { parseProfileWindow } from "@/lib/publicProfileData";
import {
  aggregateDailyUsage,
  buildUsageChartData,
} from "@/components/profile/usageChartData";
import type { DailyContribution } from "@/lib/types";

const EMPTY_TOKENS = {
  input: 0,
  output: 0,
  cacheRead: 0,
  cacheWrite: 0,
  reasoning: 0,
};

function contribution(date: string, tokens: number): DailyContribution {
  return {
    date,
    totals: { tokens, cost: 0, messages: 1 },
    intensity: 1,
    tokenBreakdown: { ...EMPTY_TOKENS, input: tokens },
    clients: [
      {
        client: "claude",
        modelId: "claude-test",
        tokens: { ...EMPTY_TOKENS, input: tokens },
        cost: 0,
        messages: 1,
      },
    ],
  };
}

describe("profile custom range limit", () => {
  it("accepts 370 days and rejects 371 days, both ends included", () => {
    expect(MAX_PROFILE_RANGE_DAYS).toBe(370);
    expect(parseProfileCustomRange("2025-11-27", "2026-12-01")).toEqual({
      range: { start: "2025-11-27", end: "2026-12-01" },
      error: null,
    });
    expect(parseProfileCustomRange("2025-11-26", "2026-12-01")).toEqual({
      range: null,
      error: "Choose a range of 370 days or fewer.",
    });
  });

  it("gives no message for an incomplete or reversed range", () => {
    expect(parseProfileCustomRange("2026-06-10", "")).toEqual({
      range: null,
      error: null,
    });
    expect(parseProfileCustomRange("2026-06-12", "2026-06-10")).toEqual({
      range: null,
      error: null,
    });
  });

  it("falls back to lifetime for a link longer than 370 days", () => {
    expect(parseProfileWindow("custom", "2025-11-27", "2026-12-01")).toEqual({
      period: "custom",
      customRange: { start: "2025-11-27", end: "2026-12-01" },
    });
    expect(parseProfileWindow("custom", "2025-11-26", "2026-12-01")).toEqual({
      period: "all",
      customRange: null,
    });
  });

  it("averages a sparse accepted range over calendar days", () => {
    const { range } = parseProfileCustomRange("2025-11-27", "2026-12-01");
    if (!range) throw new Error("expected an accepted range");
    const days = aggregateDailyUsage(
      [contribution("2025-11-27", 100), contribution("2026-12-01", 700)],
      range.start,
      range.end,
    );
    const chart = buildUsageChartData(days, "tokens", "all", "average", 7);

    expect(days).toHaveLength(370);
    expect(chart.dailyTotals.at(-1)).toBe(100);
  });
});
