/**
 * Per-user hide list for submitted usage (`users.hidden_usage`).
 *
 * Display only. A hidden client or model is no longer listed by name on
 * public pages (profile breakdowns, model pages, explore rankings, scoped
 * leaderboard searches); the profile shows it as one unnamed "hidden"
 * amount instead. Totals and ranks still count it, and the stored usage rows
 * are never modified.
 *
 * Matching rules, shared by `filterSourceBreakdown` and the SQL predicates in
 * `./sql.ts`:
 *  - Client keys are compared lowercased, after folding legacy aliases
 *    (`kilocode` is `kilo`).
 *  - Models are the cells of a client entry: the keys of its `models` map, or,
 *    for rows written before per-model maps existed, its legacy `modelId`
 *    (`"unknown"` when it has none). This is the same expansion the explore
 *    rollups use.
 *  - Model ids are compared exactly.
 */

export interface HiddenUsage {
  clients: string[];
  models: string[];
}

export const MAX_HIDDEN_USAGE_ENTRIES = 200;
export const MAX_HIDDEN_USAGE_KEY_LENGTH = 256;

/** Mirrors LEGACY_CLIENT_ALIASES in the submit route. */
export const HIDDEN_USAGE_CLIENT_ALIASES: Readonly<Record<string, string>> = {
  kilocode: "kilo",
};

export const UNKNOWN_MODEL_KEY = "unknown";

const COST_EPSILON = 1e-6;

export function normalizeHiddenClientKey(key: string): string {
  const lower = key.trim().toLowerCase();
  return HIDDEN_USAGE_CLIENT_ALIASES[lower] ?? lower;
}

function uniqueSorted(values: Iterable<string>): string[] {
  return Array.from(new Set(values)).sort((a, b) => a.localeCompare(b));
}

/**
 * Canonical form of a hide list: trimmed, deduplicated, sorted, client keys
 * normalized. Returns null when nothing is hidden, which is what the column
 * stores in that case so readers can skip the work entirely.
 */
export function normalizeHiddenUsage(
  input: { clients?: readonly string[]; models?: readonly string[] } | null | undefined,
): HiddenUsage | null {
  if (!input) return null;
  const clients = uniqueSorted(
    (input.clients ?? []).map(normalizeHiddenClientKey).filter((key) => key.length > 0),
  );
  const models = uniqueSorted(
    (input.models ?? []).map((key) => key.trim()).filter((key) => key.length > 0),
  );
  return clients.length === 0 && models.length === 0 ? null : { clients, models };
}

/** Tolerant reader for the stored column (or a JSON string of it). */
export function parseHiddenUsage(value: unknown): HiddenUsage | null {
  let parsed = value;
  if (typeof parsed === "string") {
    try {
      parsed = JSON.parse(parsed);
    } catch {
      return null;
    }
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
  const record = parsed as Record<string, unknown>;
  const strings = (list: unknown) =>
    Array.isArray(list) ? list.filter((item): item is string => typeof item === "string") : [];
  return normalizeHiddenUsage({
    clients: strings(record.clients),
    models: strings(record.models),
  });
}

export function isHiddenClient(hidden: HiddenUsage | null, client: string): boolean {
  return Boolean(hidden && hidden.clients.includes(normalizeHiddenClientKey(client)));
}

export function isHiddenModel(hidden: HiddenUsage | null, model: string): boolean {
  return Boolean(hidden && hidden.models.includes(model));
}

export interface UsageParts {
  tokens: number;
  cost: number;
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  reasoning: number;
  messages: number;
}

const PART_KEYS = [
  "tokens",
  "cost",
  "input",
  "output",
  "cacheRead",
  "cacheWrite",
  "reasoning",
  "messages",
] as const satisfies readonly (keyof UsageParts)[];

export function emptyUsageParts(): UsageParts {
  return { tokens: 0, cost: 0, input: 0, output: 0, cacheRead: 0, cacheWrite: 0, reasoning: 0, messages: 0 };
}

function partNumber(value: unknown): number {
  const n = typeof value === "number" ? value : Number(value);
  return Number.isFinite(n) ? n : 0;
}

function readParts(value: unknown): UsageParts {
  const parts = emptyUsageParts();
  if (!value || typeof value !== "object" || Array.isArray(value)) return parts;
  const record = value as Record<string, unknown>;
  for (const key of PART_KEYS) parts[key] = partNumber(record[key]);
  return parts;
}

export function addUsageParts(target: UsageParts, source: UsageParts): UsageParts {
  for (const key of PART_KEYS) target[key] += source[key];
  return target;
}

function isNonEmptyObject(value: unknown): value is Record<string, unknown> {
  return (
    Boolean(value) &&
    typeof value === "object" &&
    !Array.isArray(value) &&
    Object.keys(value as object).length > 0
  );
}

type ClientEntry = Record<string, unknown>;

export interface FilteredBreakdown<T> {
  /** The breakdown without hidden clients and models; the input object when nothing matched. */
  breakdown: T;
  /** What was taken out, for the unnamed "hidden" amount. */
  hidden: UsageParts;
  /** True when at least one client or model was removed. */
  changed: boolean;
}

/**
 * Removes hidden clients and models from one `source_breakdown` value.
 *
 * Never mutates its input. A hidden model is taken out of its client's
 * `models` map and its numbers are subtracted from the client's totals; a
 * client left with nothing to show is dropped. A legacy client entry (no
 * `models` map) is a single cell, so hiding its model drops the entry.
 */
export function filterSourceBreakdown<T>(
  sourceBreakdown: T,
  hidden: HiddenUsage | null,
): FilteredBreakdown<T> {
  const hiddenParts = emptyUsageParts();
  if (
    !hidden ||
    !sourceBreakdown ||
    typeof sourceBreakdown !== "object" ||
    Array.isArray(sourceBreakdown)
  ) {
    return { breakdown: sourceBreakdown, hidden: hiddenParts, changed: false };
  }


  let changed = false;
  // Prototype-free, so a stored key such as "__proto__" stays an ordinary key.
  const result: Record<string, unknown> = Object.create(null);
  for (const [clientKey, rawEntry] of Object.entries(sourceBreakdown as Record<string, unknown>)) {
    if (isHiddenClient(hidden, clientKey)) {
      addUsageParts(hiddenParts, readParts(rawEntry));
      changed = true;
      continue;
    }
    if (!rawEntry || typeof rawEntry !== "object" || Array.isArray(rawEntry) || hidden.models.length === 0) {
      result[clientKey] = rawEntry;
      continue;
    }

    const entry = rawEntry as ClientEntry;
    if (!isNonEmptyObject(entry.models)) {
      const legacyModel =
        typeof entry.modelId === "string" && entry.modelId !== "" ? entry.modelId : UNKNOWN_MODEL_KEY;
      if (isHiddenModel(hidden, legacyModel)) {
        addUsageParts(hiddenParts, readParts(entry));
        changed = true;
        continue;
      }
      result[clientKey] = entry;
      continue;
    }

    const removed = emptyUsageParts();
    const models: Record<string, unknown> = Object.create(null);
    for (const [modelKey, model] of Object.entries(entry.models)) {
      if (isHiddenModel(hidden, modelKey)) {
        addUsageParts(removed, readParts(model));
      } else {
        models[modelKey] = model;
      }
    }
    if (Object.keys(models).length === Object.keys(entry.models).length) {
      result[clientKey] = entry;
      continue;
    }

    changed = true;
    addUsageParts(hiddenParts, removed);
    const remaining: ClientEntry = { ...entry, models };
    for (const key of PART_KEYS) {
      if (key in entry) remaining[key] = Math.max(0, partNumber(entry[key]) - removed[key]);
    }
    // A client entry whose every model is hidden has nothing left to show,
    // unless its own totals exceed what its models accounted for. Cost is
    // compared with a tolerance: subtracting float costs can leave residue.
    if (
      Object.keys(models).length > 0 ||
      partNumber(remaining.tokens) > 0 ||
      partNumber(remaining.cost) > COST_EPSILON
    ) {
      result[clientKey] = remaining;
    }
  }

  return changed
    ? { breakdown: result as T, hidden: hiddenParts, changed }
    : { breakdown: sourceBreakdown, hidden: hiddenParts, changed };
}
