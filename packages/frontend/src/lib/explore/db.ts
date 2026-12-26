/**
 * Database rollups for the explore surfaces.
 *
 * Reads daily_breakdown.source_breakdown (the JSON the submit route writes:
 * client -> { tokens, cost, ..., models: { rawModelId -> {...} } }) and folds it
 * into facts that ./rollup.ts aggregates. Accounts with
 * users.leaderboard_hidden = true are excluded in every query. Cells an
 * account hid (users.hidden_usage, see lib/hiddenUsage) never become facts,
 * so no model page or ranking names them; per-user totals keep them.
 *
 * Public loaders cache bounded partitions (revalidate 600 s). Shared cache
 * dependencies are resolved outside cache callbacks. The compute* functions
 * are exported uncached for scripts and measurements.
 */
import { createHash } from "node:crypto";
import { getExploreCacheGeneration, withExploreRevision } from "./revision";
import { partitionedCache } from "./partitionedCache";
import { ExploreRefreshUnavailable, previousPeriodSnapshot, refreshSnapshot } from "./snapshot";
import { foldModelMixes, type ModelMixRollup } from "@/lib/benchmarks/usage";
import { sql, type SQL } from "drizzle-orm";
import { db } from "@/lib/db";
import { isHiddenCellSql, isHiddenClientSql, isHiddenModelSql, modelCellsSql } from "@/lib/hiddenUsage/sql";
import { isIdentifiedModelKey, modelKey } from "./modelKey";
import {
  buildDailyTokens,
  buildModelCatalog,
  buildModelDetail,
  buildPeriodRollup,
  type CatalogEntry,
  type ModelCatalog,
  type ModelUserClientCell,
  type PeriodRollup,
  type UsageFact,
  type UserTotals,
} from "./rollup";
import type { DailyTokens, ExplorePeriod, ModelDetail } from "./types";
import { maxAnchorDate, queryStart, resolveWindow, toIsoDate, type ExploreWindow } from "./window";

export { EXPLORE_REVALIDATE_SECONDS } from "./partitionedCache";
const CACHE_VERSION = "v7-shared-refresh";

// Only concurrent work is shared in process. Next's tagged cache and the
// short database handoff both use the committed privacy revision.
interface PendingLoad { readers: number; settled: boolean; result?: Promise<unknown> }
const pending = new Map<string, PendingLoad>();
async function shareColdLoad<T>(key: string, read: (computeOnce: (compute: () => Promise<T>) => Promise<T>) => Promise<T>): Promise<T> {
  const entry = pending.get(key) ?? { readers: 0, settled: true };
  entry.readers++;
  pending.set(key, entry);
  const release = () => {
    if (entry.readers === 0 && entry.settled && pending.get(key) === entry) pending.delete(key);
  };
  try {
    // Each reader still enters Next's cache to record its route dependencies.
    // A stale reader can finish BEFORE its background refresh; retain that
    // computation until it settles so subsequent requests share the SQL too.
    return await read((compute) => {
      if (!entry.result) {
        entry.settled = false;
        entry.result = compute().finally(() => { entry.settled = true; release(); });
      }
      return entry.result as Promise<T>;
    });
  } finally {
    entry.readers--;
    release();
  }
}

type DbExecutor = Pick<typeof db, "execute">;

/** Visible (not leaderboard-hidden) day rows. */
const VISIBLE_DAYS = sql`
  daily_breakdown d
  INNER JOIN submissions s ON s.id = d.submission_id
  INNER JOIN users u ON u.id = s.user_id
`;

// Guard the expansion itself: a separate object filter on daily_breakdown
// can underestimate the row count and lead to a large sort.
const CLIENT_CELLS = sql`jsonb_each(CASE
  WHEN jsonb_typeof(d.source_breakdown) = 'object' THEN d.source_breakdown
  ELSE '{}'::jsonb
END) AS c(key, value)`;

/**
 * Model cells of one client entry. Rows written before per-model maps existed
 * carry a single legacy `modelId` (or nothing): treat the client entry itself
 * as that one model, so its tokens still count (as "unknown" when unnamed).
 */
const MODEL_CELLS = sql`jsonb_each(${modelCellsSql(sql`c.value`)}) AS m(key, value)`;

const CELL_TOKENS = sql`COALESCE((m.value->>'tokens')::float8, 0)`;

/**
 * Hide lists keyed by user id, as JSON. Read separately instead of joining
 * `u.hidden_usage` because Vercel preview builds prerender these pages against
 * production's database without migrating it: until the column exists there,
 * nothing counts as hidden.
 */
async function loadHideLists(executor: DbExecutor = db): Promise<string> {
  try {
    const rows = await executor.execute<{ id: string; hidden_usage: unknown }>(sql`
      SELECT id::text AS id, hidden_usage - 'mcp' AS hidden_usage
      FROM users WHERE hidden_usage IS NOT NULL
        AND (hidden_usage->'clients' <> '[]'::jsonb OR hidden_usage->'models' <> '[]'::jsonb)
    `);
    return JSON.stringify(Object.fromEntries(rows.map((row) => [row.id, row.hidden_usage])));
  } catch (error) {
    const code = (error as { code?: string; cause?: { code?: string } }).cause?.code ?? (error as { code?: string }).code;
    if (code === "42703") return "{}"; // undefined_column
    throw error;
  }
}

function hideListOf(hideLists: string): SQL {
  return sql`(${hideLists}::jsonb -> u.id::text)`;
}

/** A cell the account hid (by client or by model). */
function hiddenCell(hideLists: string): SQL {
  return isHiddenCellSql(hideListOf(hideLists), sql`c.key`, sql`m.key`);
}

function visibleCell(hideLists: string): SQL {
  return sql`NOT ${hiddenCell(hideLists)}`;
}

function num(value: unknown): number {
  const n = typeof value === "number" ? value : Number(value);
  return Number.isFinite(n) ? n : 0;
}

function parseJsonArray<T>(value: unknown): T[] {
  const parsed = typeof value === "string" ? JSON.parse(value) : value;
  return Array.isArray(parsed) ? (parsed as T[]) : [];
}

interface Bounds {
  firstDate: string | null;
  latestDate: string | null;
}

export async function computeBounds(now: Date = new Date(), executor: DbExecutor = db): Promise<Bounds> {
  const rows = await executor.execute<{ first_date: string | null; latest_date: string | null }>(sql`
    SELECT to_char(MIN(d.date), 'YYYY-MM-DD') AS first_date, to_char(MAX(d.date), 'YYYY-MM-DD') AS latest_date
    FROM ${VISIBLE_DAYS}
    WHERE u.leaderboard_hidden = false AND d.tokens > 0 AND d.date <= ${maxAnchorDate(now)}
  `);
  return { firstDate: rows[0]?.first_date ?? null, latestDate: rows[0]?.latest_date ?? null };
}

export async function computeWindow(
  period: ExplorePeriod,
  now: Date = new Date(),
  executor: DbExecutor = db,
): Promise<ExploreWindow> {
  const bounds = await computeBounds(now, executor);
  return resolveWindow(period, bounds, toIsoDate(now.getTime()));
}

export async function computeCatalogEntries(executor: DbExecutor = db): Promise<CatalogEntry[]> {
  const hideLists = await loadHideLists(executor);
  const rows = await executor.execute<Record<string, unknown>>(sql`
    SELECT c.key AS client, m.key AS model, to_char(MIN(d.date), 'YYYY-MM-DD') AS first_seen, SUM(${CELL_TOKENS}) AS tokens
    FROM ${VISIBLE_DAYS}
    CROSS JOIN LATERAL ${CLIENT_CELLS}
    CROSS JOIN LATERAL ${MODEL_CELLS}
    WHERE u.leaderboard_hidden = false
      AND jsonb_typeof(c.value) = 'object'
      AND ${CELL_TOKENS} > 0
      AND ${visibleCell(hideLists)}
    GROUP BY 1, 2
  `);
  return rows.map((r) => ({ client: String(r.client), model: String(r.model), firstSeen: String(r.first_seen), tokens: num(r.tokens) }));
}

export async function computeCatalog(executor: DbExecutor = db): Promise<ModelCatalog> {
  return buildModelCatalog(await computeCatalogEntries(executor));
}

export async function computeFacts(window: ExploreWindow, executor: DbExecutor = db): Promise<UsageFact[]> {
  return (await computeFactsWithHidden(window, executor)).facts.filter((fact) => !fact.modelHidden);
}

/**
 * Facts for the period rollup. A cell whose model is hidden under a visible
 * client stays a fact flagged `modelHidden`: it still counts toward that
 * client's agent row, but never names its model. Cells of a hidden client are
 * not facts at all; only their identified tokens are returned, for coverage,
 * whose denominator (the per-user totals) includes them.
 */
async function computeFactsWithHidden(
  window: ExploreWindow,
  executor: DbExecutor = db,
): Promise<{ facts: UsageFact[]; hiddenIdentifiedTokens: number }> {
  const hideLists = await loadHideLists(executor);
  // One submission per user: group all their devices together without sorting
  // every account's cells at once. Visibility depends only on the raw keys and user.
  const rows = await executor.execute<Record<string, unknown>>(sql`
    SELECT s.user_id::text AS user_id, f.client, f.model, f.current,
      ${isHiddenClientSql(hideListOf(hideLists), sql`f.client`)} AS hidden_client,
      ${isHiddenModelSql(hideListOf(hideLists), sql`f.model`)} AS hidden_model,
      f.tokens, f.cost, f.input, f.output, f.cache_read, f.cache_write, f.reasoning
    FROM submissions s
    INNER JOIN users u ON u.id = s.user_id
    CROSS JOIN LATERAL (
      SELECT c.key AS client, m.key AS model, (d.date >= ${window.start}) AS current,
        SUM(${CELL_TOKENS}) AS tokens,
        SUM(COALESCE((m.value->>'cost')::float8, 0)) AS cost,
        SUM(COALESCE((m.value->>'input')::float8, 0)) AS input,
        SUM(COALESCE((m.value->>'output')::float8, 0)) AS output,
        SUM(COALESCE((m.value->>'cacheRead')::float8, 0)) AS cache_read,
        SUM(COALESCE((m.value->>'cacheWrite')::float8, 0)) AS cache_write,
        SUM(COALESCE((m.value->>'reasoning')::float8, 0)) AS reasoning
      FROM daily_breakdown d
      CROSS JOIN LATERAL ${CLIENT_CELLS}
      CROSS JOIN LATERAL ${MODEL_CELLS}
      WHERE d.submission_id = s.id
        AND d.date >= ${queryStart(window)} AND d.date <= ${window.end}
        AND jsonb_typeof(c.value) = 'object'
        AND ${CELL_TOKENS} > 0
      GROUP BY 1, 2, 3
    ) f
    WHERE u.leaderboard_hidden = false
  `);
  const flag = (value: unknown) => value === true || value === "t";
  let hiddenIdentifiedTokens = 0;
  const clientVisibleRows = rows.filter((r) => {
    if (!flag(r.hidden_client)) return true;
    if (flag(r.current) && isIdentifiedModelKey(modelKey(String(r.model)))) {
      hiddenIdentifiedTokens += Math.max(0, num(r.tokens));
    }
    return false;
  });
  const facts = clientVisibleRows.map((r) => ({
    userId: String(r.user_id),
    client: String(r.client),
    model: String(r.model),
    current: r.current === true || r.current === "t",
    tokens: num(r.tokens),
    cost: num(r.cost),
    input: num(r.input),
    output: num(r.output),
    cacheRead: num(r.cache_read),
    cacheWrite: num(r.cache_write),
    reasoning: num(r.reasoning),
    ...(flag(r.hidden_model) ? { modelHidden: true } : {}),
  }));
  return { facts, hiddenIdentifiedTokens };
}

export async function computeUserTotals(window: ExploreWindow, executor: DbExecutor = db): Promise<UserTotals[]> {
  const rows = await executor.execute<Record<string, unknown>>(sql`
    SELECT u.id::text AS user_id, u.username, u.display_name, u.avatar_url,
      SUM(d.tokens)::float8 AS tokens,
      SUM(d.cost)::float8 AS cost,
      (COUNT(DISTINCT d.date) FILTER (WHERE d.tokens > 0))::int AS active_days,
      to_char(MAX(s.updated_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS last_submitted_at
    FROM ${VISIBLE_DAYS}
    WHERE u.leaderboard_hidden = false AND d.date >= ${window.start} AND d.date <= ${window.end}
    GROUP BY u.id, u.username, u.display_name, u.avatar_url
  `);
  return rows.map((r) => ({
    userId: String(r.user_id),
    username: String(r.username),
    displayName: (r.display_name as string | null) ?? null,
    avatarUrl: (r.avatar_url as string | null) ?? null,
    tokens: num(r.tokens),
    cost: num(r.cost),
    activeDays: num(r.active_days),
    lastSubmittedAt: (r.last_submitted_at as string | null) ?? null,
  }));
}

/** One person's daily totals. Reads only that person's rows, never the whole window. */
export async function computeDailyTokens(username: string, now: Date = new Date()): Promise<DailyTokens | null> {
  const rows = await db.execute<{ date: string; tokens: unknown }>(sql`
    SELECT to_char(d.date, 'YYYY-MM-DD') AS date, SUM(d.tokens)::float8 AS tokens
    FROM ${VISIBLE_DAYS}
    WHERE lower(u.username) = ${username.toLowerCase()} AND u.leaderboard_hidden = false AND d.tokens > 0
    GROUP BY 1
  `);
  return buildDailyTokens(rows.map((r) => ({ date: String(r.date), tokens: num(r.tokens) })), toIsoDate(now.getTime()));
}

interface PeriodData {
  rollup: PeriodRollup;
  mixes: ModelMixRollup;
}

async function computePeriodData(
  period: ExplorePeriod,
  catalog: ModelCatalog,
  now: Date = new Date(),
  executor: DbExecutor = db,
): Promise<PeriodData> {
  const window = await computeWindow(period, now, executor);
  const { facts, hiddenIdentifiedTokens } = await computeFactsWithHidden(window, executor);
  const users = await computeUserTotals(window, executor);
  return {
    rollup: buildPeriodRollup({ window, facts, users, catalog, hiddenIdentifiedTokens }),
    mixes: foldModelMixes(window, facts),
  };
}

export async function computePeriodRollup(
  period: ExplorePeriod,
  catalog?: ModelCatalog,
  now: Date = new Date(),
  executor: DbExecutor = db,
): Promise<PeriodRollup> {
  // This uncached entry point does not call any cached dependencies either.
  return (await computePeriodData(period, catalog ?? await computeCatalog(executor), now, executor)).rollup;
}

type DetailQueryResult = {
  trend: unknown;
  cells: unknown;
  user_days: unknown;
};

function inList(values: string[]): SQL {
  return sql.join(
    values.map((v) => sql`${v}`),
    sql`, `,
  );
}

/**
 * jsonpath that is true for a day whose breakdown names one of `rawModels`,
 * either as a key of a client's per-model map or as its legacy `modelId`.
 *
 * It is a cheap necessary condition, checked on the stored JSON before any
 * expansion, so a model's detail only expands the days that mention it rather
 * than every day in the window. MODEL_CELLS still decides which cells count.
 * JSON string syntax is valid jsonpath string syntax, so the names are quoted
 * with JSON.stringify.
 */
export function mentionsModelPath(rawModels: string[]): string {
  const tests = rawModels.flatMap((raw) => {
    const name = JSON.stringify(raw);
    return [`exists(@.models.${name})`, `@.modelId == ${name}`];
  });
  return `$.* ? (${tests.join(" || ")})`;
}

/**
 * The catalog covers all time, so a known model can have no usage in a
 * shorter period. Such a period has no detail: the model page then falls
 * back to all time instead of showing an empty window.
 */
function hasPeriodUsage(rollup: PeriodRollup, key: string): boolean {
  return rollup.models.some((m) => m.key === key);
}

export async function computeModelDetail(
  rawKey: string,
  period: ExplorePeriod,
  deps?: { catalog?: ModelCatalog; rollup?: PeriodRollup; now?: Date },
): Promise<ModelDetail | null> {
  const key = modelKey(rawKey);
  if (!isIdentifiedModelKey(key)) return null;
  const catalog = deps?.catalog ?? (await getModelCatalog());
  const aliases = catalog.aliases[key];
  if (!aliases || aliases.length === 0) return null;
  const rollup = deps?.rollup ?? (await getPeriodRollup(period));
  if (!hasPeriodUsage(rollup, key)) return null;
  // Same window as the rollup the summary comes from, even if that rollup is cached.
  const window = resolveWindow(period, { firstDate: rollup.coverage.start, latestDate: rollup.coverage.end }, rollup.coverage.end);
  const hideLists = await loadHideLists();

  const rows = await db.execute<DetailQueryResult>(sql`
    WITH cells AS MATERIALIZED (
      SELECT s.user_id, d.date, c.key AS client,
        ${CELL_TOKENS} AS tokens,
        COALESCE((m.value->>'cost')::float8, 0) AS cost,
        COALESCE((m.value->>'input')::float8, 0) AS input,
        COALESCE((m.value->>'output')::float8, 0) AS output,
        COALESCE((m.value->>'cacheRead')::float8, 0) AS cache_read,
        COALESCE((m.value->>'cacheWrite')::float8, 0) AS cache_write,
        COALESCE((m.value->>'reasoning')::float8, 0) AS reasoning
      FROM ${VISIBLE_DAYS}
      CROSS JOIN LATERAL jsonb_each(d.source_breakdown) AS c(key, value)
      CROSS JOIN LATERAL ${MODEL_CELLS}
      WHERE u.leaderboard_hidden = false
        AND d.date >= ${window.start} AND d.date <= ${window.end}
        AND jsonb_typeof(d.source_breakdown) = 'object'
        AND d.source_breakdown @? ${mentionsModelPath(aliases)}::jsonpath
        AND jsonb_typeof(c.value) = 'object'
        AND m.key IN (${inList(aliases)})
        AND ${CELL_TOKENS} > 0
        AND ${visibleCell(hideLists)}
    ),
    trend AS (
      SELECT to_char(date, 'YYYY-MM-DD') AS date, COUNT(DISTINCT user_id)::int AS "activeUsers", SUM(tokens) AS tokens
      FROM cells GROUP BY date
    ),
    user_client AS (
      SELECT u.username, u.display_name AS "displayName", u.avatar_url AS "avatarUrl", cells.client,
        SUM(tokens) AS tokens, SUM(cost) AS cost, SUM(input) AS input, SUM(output) AS output,
        SUM(cache_read) AS "cacheRead", SUM(cache_write) AS "cacheWrite", SUM(reasoning) AS reasoning
      FROM cells INNER JOIN users u ON u.id = cells.user_id
      GROUP BY u.id, u.username, u.display_name, u.avatar_url, cells.client
    ),
    user_days AS (
      SELECT u.username, COUNT(DISTINCT cells.date)::int AS days
      FROM cells INNER JOIN users u ON u.id = cells.user_id
      GROUP BY u.id, u.username
    )
    SELECT
      COALESCE((SELECT json_agg(trend) FROM trend), '[]'::json) AS trend,
      COALESCE((SELECT json_agg(user_client) FROM user_client), '[]'::json) AS cells,
      COALESCE((SELECT json_agg(user_days) FROM user_days), '[]'::json) AS user_days
  `);
  const result = rows[0];
  const trend = parseJsonArray<{ date: string; activeUsers: number; tokens: number }>(result?.trend).map((p) => ({
    date: p.date,
    activeUsers: num(p.activeUsers),
    tokens: num(p.tokens),
  }));
  const cells = parseJsonArray<ModelUserClientCell>(result?.cells).map((c) => ({
    username: String(c.username),
    displayName: c.displayName ?? null,
    avatarUrl: c.avatarUrl ?? null,
    client: String(c.client),
    tokens: num(c.tokens),
    cost: num(c.cost),
    input: num(c.input),
    output: num(c.output),
    cacheRead: num(c.cacheRead),
    cacheWrite: num(c.cacheWrite),
    reasoning: num(c.reasoning),
  }));
  const userDays: Record<string, number> = Object.create(null);
  for (const row of parseJsonArray<{ username: string; days: number }>(result?.user_days)) {
    userDays[String(row.username)] = num(row.days);
  }
  return buildModelDetail({ key, window, rollup, catalog, trend, cells, userDays });
}

async function getCatalogForGeneration(generation: string): Promise<ModelCatalog> {
  return shareColdLoad(`${generation}:catalog`, (once) =>
    partitionedCache(
      () => once(() => refreshSnapshot("catalog", CACHE_VERSION, generation, computeCatalog)),
      ["explore", CACHE_VERSION, generation, "catalog"],
    ));
}

export async function getModelCatalog(): Promise<ModelCatalog> {
  return withExploreRevision(getCatalogForGeneration);
}

async function getPeriodData(
  period: ExplorePeriod,
  revision: string,
  model?: string,
): Promise<PeriodData & { refreshError?: ExploreRefreshUnavailable }> {
  // Never put this lookup inside the cached callback: Next bypasses nested
  // unstable_cache reads, even when a catalog entry is already warm.
  return shareColdLoad(`${revision}:period:${period}`, async (once) => {
    const catalog = await getCatalogForGeneration(revision);
    try {
      return await partitionedCache(
        () => once(() => refreshSnapshot(period, CACHE_VERSION, revision,
          (reader) => computePeriodData(period, catalog, new Date(), reader))),
        ["explore", CACHE_VERSION, revision, "period", period],
      );
    } catch (error) {
      if (!(error instanceof ExploreRefreshUnavailable)) throw error;
      // Outside the manifest cache so the next request can pick up a fresh
      // publication. A missing row in an older rollup cannot prove no usage.
      const prior = await shareColdLoad<PeriodData | null>(`${revision}:previous:${period}`, (once) =>
        once(() => previousPeriodSnapshot<PeriodData>(period, CACHE_VERSION, revision)));
      if (!prior || (model && !hasPeriodUsage(prior.rollup, model))) throw error;
      return { ...prior, refreshError: error };
    }
  });
}

export async function getPeriodRollup(period: ExplorePeriod, model?: string): Promise<PeriodRollup> {
  return (await withExploreRevision((revision) => getPeriodData(period, revision, model))).rollup;
}

/** Pricing uses the same facts as leaderboards; do not scan them a second time. */
export async function getPeriodModelMixes(period: ExplorePeriod): Promise<ModelMixRollup> {
  return (await withExploreRevision((revision) => getPeriodData(period, revision))).mixes;
}

export async function getDailyTokens(username: string): Promise<DailyTokens | null> {
  const key = username.toLowerCase();
  const generation = await getExploreCacheGeneration();
  return shareColdLoad(`${generation}:daily:${key}`, (once) => partitionedCache(
    () => once(() => computeDailyTokens(key)),
    ["explore", CACHE_VERSION, generation, "daily", key],
  ));
}

export async function getModelDetailCached(rawKey: string, period: ExplorePeriod): Promise<ModelDetail | null> {
  const key = modelKey(rawKey);
  if (!isIdentifiedModelKey(key)) return null;
  return withExploreRevision((generation) => getDetailForGeneration(key, period, generation));
}

async function getDetailForGeneration(key: string, period: ExplorePeriod, generation: string): Promise<ModelDetail | null> {
  const catalog = await getCatalogForGeneration(generation);
  if (!catalog.aliases[key]?.length) return null;
  const { rollup, refreshError } = await getPeriodData(period, generation, key);
  // No usage in this period: skip the detail scan and its cache entry.
  if (!hasPeriodUsage(rollup, key)) return null;
  // A dependency can return its previous snapshot during ordinary SWR. Bind
  // the composed detail to that exact snapshot, not just the period name, so
  // a later fresh rollup cannot hit a detail built with the older summary.
  const dependencies = createHash("sha256").update(JSON.stringify({ catalog, rollup })).digest("hex");
  return shareColdLoad(`${generation}:model:${key}:${period}:${dependencies}`, (once) => partitionedCache(
    () => {
      // Reuse matching cached details, but never mix a recovered summary with
      // a new scan of users and trends (or publish that mix for another TTL).
      if (refreshError) throw refreshError;
      return once(() => computeModelDetail(key, period, { catalog, rollup }));
    },
    ["explore", CACHE_VERSION, generation, "model", key, period, dependencies],
  ));
}

/**
 * Benchmark results only need recent model/account pairs, not detailed people,
 * agents, previous-period facts, or an all-time catalog. Canonicalize before
 * counting so two raw aliases used by one account still count as one user.
 */
export interface ModelUsageCounts {
  start: string;
  end: string;
  counts: Record<string, number>;
}

export async function computeModelUsageCounts(period: ExplorePeriod = "30d"): Promise<ModelUsageCounts> {
  const window = await computeWindow(period);
  const hideLists = await loadHideLists();
  const rows = await db.execute<{ user_id: string; model: string }>(sql`
    SELECT DISTINCT s.user_id::text AS user_id, m.key AS model
    FROM ${VISIBLE_DAYS}
    CROSS JOIN LATERAL jsonb_each(d.source_breakdown) AS c(key, value)
    CROSS JOIN LATERAL ${MODEL_CELLS}
    WHERE u.leaderboard_hidden = false
      AND d.date >= ${window.start} AND d.date <= ${window.end}
      AND jsonb_typeof(d.source_breakdown) = 'object'
      AND jsonb_typeof(c.value) = 'object'
      AND ${CELL_TOKENS} > 0
      AND ${visibleCell(hideLists)}
  `);
  const accounts = new Map<string, Set<string>>();
  for (const row of rows) {
    const key = modelKey(row.model);
    if (!isIdentifiedModelKey(key)) continue;
    if (!accounts.has(key)) accounts.set(key, new Set());
    accounts.get(key)!.add(row.user_id);
  }
  return {
    start: window.start,
    end: window.end,
    counts: Object.fromEntries([...accounts].map(([key, users]) => [key, users.size])),
  };
}

export async function getModelUsageCounts(): Promise<ModelUsageCounts> {
  const generation = await getExploreCacheGeneration();
  return shareColdLoad(`${generation}:model-usage-counts:30d`, (once) => partitionedCache(
    () => once(() => computeModelUsageCounts("30d")),
    ["explore", CACHE_VERSION, generation, "model-usage-counts", "30d"],
  ));
}
