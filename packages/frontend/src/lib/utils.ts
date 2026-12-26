import {
  format,
  parseISO,
  startOfWeek,
  addDays,
  startOfYear,
  endOfYear,
  eachDayOfInterval,
  isSameDay,
} from "date-fns";
import type {
  DailyContribution,
  TokenContributionData,
  ClientType,
  WeekData,
  ClientContribution,
  TokenBreakdown,
} from "./types";

export function groupByWeek(contributions: DailyContribution[], year: string): WeekData[] {
  const weeks: WeekData[] = [];
  const contributionMap = new Map<string, DailyContribution>();

  for (const c of contributions) {
    contributionMap.set(c.date, c);
  }

  const yearStart = startOfYear(parseISO(`${year}-01-01`));
  const firstSunday = startOfWeek(yearStart, { weekStartsOn: 0 });

  for (let weekIndex = 0; weekIndex < 53; weekIndex++) {
    const days: (DailyContribution | null)[] = [];

    for (let dayIndex = 0; dayIndex < 7; dayIndex++) {
      const currentDate = addDays(firstSunday, weekIndex * 7 + dayIndex);
      const dateStr = format(currentDate, "yyyy-MM-dd");
      days.push(contributionMap.get(dateStr) || null);
    }

    weeks.push({ weekIndex, days });
  }

  return weeks;
}

export function getYearDates(year: string): Date[] {
  const start = startOfYear(parseISO(`${year}-01-01`));
  const end = endOfYear(parseISO(`${year}-12-31`));
  return eachDayOfInterval({ start, end });
}

export function fillMissingDays(contributions: DailyContribution[], year: string): DailyContribution[] {
  const existingDates = new Set(contributions.map((c) => c.date));
  const yearDates = getYearDates(year);
  const result: DailyContribution[] = [...contributions];

  for (const date of yearDates) {
    const dateStr = format(date, "yyyy-MM-dd");
    if (!existingDates.has(dateStr)) {
      result.push(createEmptyContribution(dateStr));
    }
  }

  return result.sort((a, b) => a.date.localeCompare(b.date));
}

function createEmptyContribution(date: string): DailyContribution {
  return {
    date,
    totals: { tokens: 0, cost: 0, messages: 0 },
    intensity: 0,
    tokenBreakdown: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0 },
    clients: [],
  };
}

export function filterByClient(data: TokenContributionData, clients: ClientType[]): TokenContributionData {
  if (clients.length === 0) return data;

  const clientSet = new Set(clients);
  const filteredContributions = data.contributions.map((day) => {
    const filteredClients = day.clients.filter((c) => clientSet.has(c.client));
    return recalculateDayTotals({ ...day, clients: filteredClients });
  });

  return {
    ...data,
    contributions: recalculateIntensity(filteredContributions),
    summary: recalculateSummary(filteredContributions, clients),
  };
}

export function filterByYear(contributions: DailyContribution[], year: string): DailyContribution[] {
  return contributions.filter((c) => c.date.startsWith(year));
}

/**
 * Toggle a client within the client filter, honoring the "empty means all" convention.
 *
 * An empty `clientFilter` is the show-all sentinel: every chip renders as active. To
 * keep the toggle in sync with that affordance, we expand an empty filter to the full
 * `availableClients` set before toggling, so clicking a highlighted chip deselects it
 * instead of collapsing the selection to that single client.
 *
 * The result is normalized back to the empty sentinel whenever the toggle would leave
 * every available client selected, or leave none selected — both states mean "show all"
 * elsewhere in the UI (the Clear/Show-all actions), so we avoid introducing a new
 * "nothing selected" sentinel.
 */
export function toggleClientFilter(
  client: ClientType,
  clientFilter: ClientType[],
  availableClients: ClientType[]
): ClientType[] {
  const effective = clientFilter.length === 0 ? [...availableClients] : clientFilter;

  const next = effective.includes(client)
    ? effective.filter((c) => c !== client)
    : [...effective, client];

  if (next.length === 0 || next.length === availableClients.length) {
    return [];
  }

  return next;
}

/**
 * Resolve the currently selected day from a date string against the live contributions.
 *
 * Storing the selected date (instead of a snapshot of the day object) lets the
 * breakdown panel re-derive its data whenever the underlying contributions change
 * (e.g. after a client filter change), so it never shows stale pre-filter totals.
 * Returns null when no date is selected or the date is absent from the current data,
 * which the caller uses to close the panel.
 */
export function resolveSelectedDay(
  selectedDate: string | null,
  contributions: DailyContribution[]
): DailyContribution | null {
  if (!selectedDate) return null;
  return contributions.find((c) => c.date === selectedDate) ?? null;
}

function recalculateDayTotals(day: DailyContribution): DailyContribution {
  const tokenBreakdown: TokenBreakdown = {
    input: 0,
    output: 0,
    cacheRead: 0,
    cacheWrite: 0,
    reasoning: 0,
  };

  let totalCost = 0;
  let totalMessages = 0;

  for (const client_contrib of day.clients) {
    tokenBreakdown.input += client_contrib.tokens.input || 0;
    tokenBreakdown.output += client_contrib.tokens.output || 0;
    tokenBreakdown.cacheRead += client_contrib.tokens.cacheRead || 0;
    tokenBreakdown.cacheWrite += client_contrib.tokens.cacheWrite || 0;
    tokenBreakdown.reasoning += client_contrib.tokens.reasoning || 0;
    totalCost += client_contrib.cost || 0;
    totalMessages += client_contrib.messages || 0;
  }

  const totalTokens =
    tokenBreakdown.input +
    tokenBreakdown.output +
    tokenBreakdown.cacheRead +
    tokenBreakdown.cacheWrite +
    tokenBreakdown.reasoning;

  return {
    ...day,
    totals: { tokens: totalTokens, cost: totalCost, messages: totalMessages },
    tokenBreakdown,
    intensity: day.intensity,
  };
}

export function recalculateIntensity(contributions: DailyContribution[]): DailyContribution[] {
  const maxTokens = Math.max(...contributions.map((c) => c.totals.tokens), 0);
  return contributions.map((c) => ({
    ...c,
    intensity: calculateIntensity(c.totals.tokens, maxTokens),
  }));
}

export function calculateIntensity(tokens: number, maxTokens: number): 0 | 1 | 2 | 3 | 4 {
  if (tokens === 0 || maxTokens === 0) return 0;
  const ratio = tokens / maxTokens;
  if (ratio >= 0.75) return 4;
  if (ratio >= 0.5) return 3;
  if (ratio >= 0.25) return 2;
  return 1;
}

export function dayHasActivity(day: DailyContribution): boolean {
  return day.totals.tokens > 0 || day.totals.cost > 0;
}

function recalculateSummary(
  contributions: DailyContribution[],
  clients: ClientType[]
): TokenContributionData["summary"] {
  const activeDays = contributions.filter(dayHasActivity);
  const totalCost = contributions.reduce((sum, c) => sum + c.totals.cost, 0);
  const totalTokens = contributions.reduce((sum, c) => sum + c.totals.tokens, 0);
  const maxCost = Math.max(...contributions.map((c) => c.totals.cost), 0);

  const modelSet = new Set<string>();
  for (const c of contributions) {
    for (const client_contrib of c.clients) {
      modelSet.add(client_contrib.modelId);
    }
  }

  return {
    totalTokens,
    totalCost,
    totalDays: contributions.length,
    activeDays: activeDays.length,
    averagePerDay: activeDays.length > 0 ? totalCost / activeDays.length : 0,
    maxCostInSingleDay: maxCost,
    clients,
    models: Array.from(modelSet),
  };
}

export function formatTokenCount(count: number): string {
  if (count >= 1_000_000_000_000) {
    const val = (count / 1_000_000_000_000).toFixed(3).replace(/\.?0+$/, '');
    return `${val}T`;
  }
  if (count >= 1_000_000_000) {
    const val = count / 1_000_000_000;
    // toFixed(1) rounds 999.95+ to "1000.0"; promote to next unit instead
    return val >= 999.95
      ? `${(val / 1000).toFixed(1)}T`
      : `${val.toFixed(1)}B`;
  }
  if (count >= 1_000_000) {
    const val = count / 1_000_000;
    return val >= 999.95
      ? `${(val / 1000).toFixed(1)}B`
      : `${val.toFixed(1)}M`;
  }
  if (count >= 1_000) {
    const val = count / 1_000;
    return val >= 999.95
      ? `${(val / 1000).toFixed(1)}M`
      : `${val.toFixed(1)}K`;
  }
  return count.toLocaleString('en-US');
}

export const formatNumber = formatTokenCount;

export function formatCurrency(amount: number): string {
  if (amount >= 1_000_000_000) {
    return `$${(amount / 1_000_000_000).toFixed(2)}B`;
  }
  if (amount >= 1_000_000) {
    const val = amount / 1_000_000;
    // toFixed(2) rounds 999.995+ to "1000.00"; promote to next unit instead
    return val >= 999.995
      ? `$${(val / 1000).toFixed(2)}B`
      : `$${val.toFixed(2)}M`;
  }
  // toFixed(2) rounds 999.995+ to "1000.00"; promote to K instead
  if (amount >= 999.995) {
    const val = amount / 1000;
    return val >= 999.995
      ? `$${(val / 1000).toFixed(2)}M`
      : `$${val.toFixed(2)}K`;
  }
  return `$${amount.toFixed(2)}`;
}

export function formatDate(dateStr: string): string {
  return format(parseISO(dateStr), "MMM d, yyyy");
}

export function formatDateFull(dateStr: string): string {
  return format(parseISO(dateStr), "MMMM d, yyyy");
}

export function getDayName(dateStr: string): string {
  return format(parseISO(dateStr), "EEEE");
}

export function calculateCurrentStreak(contributions: DailyContribution[]): number {
  const sorted = [...contributions]
    .filter(dayHasActivity)
    .sort((a, b) => b.date.localeCompare(a.date));

  if (sorted.length === 0) return 0;

  let streak = 0;
  const today = new Date();
  let expectedDate = today;

  for (const c of sorted) {
    const contributionDate = parseISO(c.date);

    if (isSameDay(contributionDate, expectedDate) || isSameDay(contributionDate, addDays(expectedDate, -1))) {
      streak++;
      expectedDate = addDays(contributionDate, -1);
    } else {
      break;
    }
  }

  return streak;
}

export function calculateLongestStreak(contributions: DailyContribution[]): number {
  const activeDates = contributions
    .filter(dayHasActivity)
    .map((c) => c.date)
    .sort();

  if (activeDates.length === 0) return 0;

  let longestStreak = 1;
  let currentStreak = 1;

  for (let i = 1; i < activeDates.length; i++) {
    const prevDate = parseISO(activeDates[i - 1]);
    const currDate = parseISO(activeDates[i]);
    const dayDiff = Math.round((currDate.getTime() - prevDate.getTime()) / (1000 * 60 * 60 * 24));

    if (dayDiff === 1) {
      currentStreak++;
      longestStreak = Math.max(longestStreak, currentStreak);
    } else {
      currentStreak = 1;
    }
  }

  return longestStreak;
}

export function findBestDay(contributions: DailyContribution[]): DailyContribution | null {
  if (contributions.length === 0) return null;
  return contributions.reduce((best, current) => {
    if (current.totals.cost !== best.totals.cost) {
      return current.totals.cost > best.totals.cost ? current : best;
    }
    return current.totals.tokens > best.totals.tokens ? current : best;
  });
}

export function hexToNumber(hex: string): number {
  return parseInt(hex.replace("#", ""), 16);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function withLegacyAliases(
  value: unknown,
  aliases: Readonly<Record<string, string>>
): Record<string, unknown> | unknown {
  if (!isRecord(value)) return value;
  const normalized = { ...value };
  for (const [current, legacy] of Object.entries(aliases)) {
    if (normalized[current] === undefined && normalized[legacy] !== undefined) {
      normalized[current] = normalized[legacy];
    }
  }
  return normalized;
}

/** Map graph exports from before the source-to-client rename to the current viewer shape. */
export function normalizeContributionData(data: unknown): unknown {
  if (!isRecord(data)) return data;

  const summary = withLegacyAliases(data.summary, { clients: "sources" });
  const contributions = Array.isArray(data.contributions)
    ? data.contributions.map((value) => {
        const day = withLegacyAliases(value, { clients: "sources" });
        if (isRecord(day) && Array.isArray(day.clients)) {
          day.clients = day.clients.map((line) => withLegacyAliases(line, { client: "source" }));
        }
        return day;
      })
    : data.contributions;

  // Keep only graph fields, not incidental metadata from older exports.
  return { meta: data.meta, summary, years: data.years, contributions };
}

function isClientType(value: unknown): value is ClientType {
  return (
    typeof value === "string" &&
    /^[a-z0-9][a-z0-9._/-]{0,95}$/.test(value) &&
    !Object.prototype.hasOwnProperty.call(Object.prototype, value)
  );
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function hasNumberFields(value: unknown, fields: readonly string[]): boolean {
  return isRecord(value) && fields.every((field) => isFiniteNumber(value[field]));
}

function hasStringFields(value: unknown, fields: readonly string[]): boolean {
  return isRecord(value) && fields.every((field) => typeof value[field] === "string");
}

function isTokenBreakdown(value: unknown): boolean {
  return hasNumberFields(value, ["input", "output", "cacheRead", "cacheWrite", "reasoning"]);
}

function isClientContribution(value: unknown): boolean {
  if (!isRecord(value)) return false;
  if (
    !isClientType(value.client) ||
    typeof value.modelId !== "string" ||
    !isFiniteNumber(value.cost) ||
    !isFiniteNumber(value.messages) ||
    !isTokenBreakdown(value.tokens)
  ) {
    return false;
  }

  if (value.models === undefined) return true;
  if (!isRecord(value.models)) return false;
  return Object.values(value.models).every((model) =>
    hasNumberFields(model, ["tokens", "cost", "input", "output", "cacheRead", "cacheWrite", "reasoning", "messages"])
  );
}

function isDailyContribution(value: unknown): boolean {
  return (
    isRecord(value) &&
    typeof value.date === "string" &&
    /^\d{4}-\d{2}-\d{2}$/.test(value.date) &&
    (value.timestampMs === undefined ||
      value.timestampMs === null ||
      (isFiniteNumber(value.timestampMs) && Number.isFinite(new Date(value.timestampMs).getTime()))) &&
    isFiniteNumber(value.intensity) &&
    Number.isInteger(value.intensity) &&
    value.intensity >= 0 &&
    value.intensity <= 4 &&
    hasNumberFields(value.totals, ["tokens", "cost", "messages"]) &&
    isTokenBreakdown(value.tokenBreakdown) &&
    Array.isArray(value.clients) &&
    value.clients.every(isClientContribution)
  );
}

export function isValidContributionData(data: unknown): data is TokenContributionData {
  if (!isRecord(data) || !isRecord(data.meta) || !isRecord(data.summary)) return false;

  return (
    typeof data.meta.generatedAt === "string" &&
    typeof data.meta.version === "string" &&
    hasStringFields(data.meta.dateRange, ["start", "end"]) &&
    hasNumberFields(data.summary, [
      "totalTokens",
      "totalCost",
      "totalDays",
      "activeDays",
      "averagePerDay",
      "maxCostInSingleDay",
    ]) &&
    Array.isArray(data.summary.clients) &&
    data.summary.clients.every(isClientType) &&
    Array.isArray(data.summary.models) &&
    data.summary.models.every((model) => typeof model === "string") &&
    Array.isArray(data.years) &&
    data.years.every(
      (year) =>
        isRecord(year) &&
        typeof year.year === "string" &&
        /^\d{4}$/.test(year.year) &&
        isFiniteNumber(year.totalTokens) &&
        isFiniteNumber(year.totalCost) &&
        hasStringFields(year.range, ["start", "end"])
    ) &&
    Array.isArray(data.contributions) &&
    data.contributions.every(isDailyContribution)
  );
}

export function groupClientsByType(clients: ClientContribution[]): Map<ClientType, ClientContribution[]> {
  const grouped = new Map<ClientType, ClientContribution[]>();

  for (const client_contrib of clients) {
    const existing = grouped.get(client_contrib.client) || [];
    existing.push(client_contrib);
    grouped.set(client_contrib.client, existing);
  }

  return grouped;
}

export function sortClientsByCost(clients: ClientContribution[]): ClientContribution[] {
  return [...clients].sort((a, b) => b.cost - a.cost);
}

export { formatDuration } from "./format";
