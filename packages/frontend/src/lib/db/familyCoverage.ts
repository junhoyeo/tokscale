import type { ClientBreakdownData } from "./helpers";
import { modelsForHighWater } from "./parserHighWater";

const COVERAGE_FIELDS = [
  "tokens", "input", "output", "cacheRead", "cacheWrite", "reasoning", "messages",
] as const;
type Coverage = Record<(typeof COVERAGE_FIELDS)[number], number>;

function addCoverage(target: Coverage, source: Partial<Coverage>): void {
  for (const field of COVERAGE_FIELDS) target[field] += source[field] ?? 0;
}

function emptyCoverage(): Coverage {
  return { tokens: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0, messages: 0 };
}

function familyCoverage(cells: Array<ClientBreakdownData | undefined>) {
  const total = emptyCoverage();
  const models = new Map<string, Coverage>();
  for (const cell of cells) {
    if (!cell) continue;
    addCoverage(total, cell);
    // Share the credited-ledger normalization: legacy singleton modelId and
    // scalar bucket/message remainders must not disappear from model coverage.
    // An unattributed remainder stays "unknown", never a guessed new model.
    for (const [id, model] of Object.entries(modelsForHighWater(cell))) {
      const count = models.get(id) ?? emptyCoverage();
      addCoverage(count, model);
      models.set(id, count);
    }
  }
  return { total, models };
}

function covers(previous: Coverage, incoming?: Coverage): boolean {
  return COVERAGE_FIELDS.every((field) => {
    const before = previous[field];
    const after = incoming?.[field] ?? 0;
    return Number.isSafeInteger(before) && Number.isSafeInteger(after)
      && before >= 0 && after >= before;
  });
}

/** A split can move usage between clients, but cannot lose a credited model or token bucket. */
export function coversFamilyDay(
  previousCells: Array<ClientBreakdownData | undefined>,
  incomingCells: Array<ClientBreakdownData | undefined>
): boolean {
  const previous = familyCoverage(previousCells);
  const incoming = familyCoverage(incomingCells);
  return covers(previous.total, incoming.total) && [...previous.models].every(
    ([id, count]) => covers(count, incoming.models.get(id))
  );
}
