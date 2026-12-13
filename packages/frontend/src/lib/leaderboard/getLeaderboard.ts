import { getLeaderboardDateRange } from "./dateRange";
import type { ReportDateRange } from "@/lib/reportingPeriods";
import { unstable_cache } from "next/cache";
import { db, users } from "@/lib/db";
import {
  USERNAME_LOOKUP_LIMIT,
  getSingleUsernameMatch,
  normalizeUsernameCacheKey,
  usernameEqualsIgnoreCase,
} from "@/lib/db/usernameLookup";
import { sql } from "drizzle-orm";
import type {
  LeaderboardData,
  LeaderboardUser,
  Period,
  SortBy,
} from "@/lib/leaderboard/types";
import {
  hasDirectives,
  parseSearchDirectives,
} from "@/lib/leaderboard/searchDirectives";
import { isHiddenClientSql, isHiddenModelSql } from "@/lib/hiddenUsage/sql";

export type {
  LeaderboardData,
  LeaderboardUser,
  Period,
  SortBy,
} from "@/lib/leaderboard/types";

type LeaderboardQueryResult = {
  users: unknown;
  totalUsers: number | string | null;
  totalTokens: number | string | null;
  totalCost: number | string | null;
  uniqueUsers: number | string | null;
};

type RankedLeaderboardDbRow = {
  rank: number | string | null;
  userId: string;
  username: string;
  displayName: string | null;
  avatarUrl: string | null;
  totalTokens: number | string | null;
  totalCost: number | string | null;
};

type ScopedAllTimeAggregateRow = {
  userId: string;
  totalTokens: string;
  totalCost: string;
};

type ScopedAllTimeAggregateCachePayload =
  | { kind: "rows"; rows: ScopedAllTimeAggregateRow[] }
  | { kind: "oversized" };

const SCOPED_ALL_TIME_CACHE_MAX_BYTES = 1024 * 1024;

function mapLeaderboardUser(row: RankedLeaderboardDbRow): LeaderboardUser {
  return {
    rank: Number(row.rank) || 0,
    userId: row.userId,
    username: row.username,
    displayName: row.displayName,
    avatarUrl: row.avatarUrl,
    totalTokens: Number(row.totalTokens) || 0,
    totalCost: Number(row.totalCost) || 0,
  };
}

function parseLeaderboardUsers(value: unknown): LeaderboardUser[] {
  let rows = value;
  if (typeof rows === "string") {
    try {
      rows = JSON.parse(rows);
    } catch (error) {
      throw new Error("Leaderboard query returned malformed users JSON", {
        cause: error,
      });
    }
  }
  if (!Array.isArray(rows)) {
    throw new Error("Leaderboard query returned a non-array users payload");
  }
  return rows.map((row) => {
    if (!row || typeof row !== "object") {
      throw new Error("Leaderboard query returned an invalid user row");
    }
    return mapLeaderboardUser(row as RankedLeaderboardDbRow);
  });
}

function buildLeaderboardData(
  row: LeaderboardQueryResult | undefined,
  page: number,
  limit: number,
  period: Period,
  sortBy: SortBy,
): LeaderboardData {
  if (!row) {
    return {
      users: [],
      pagination: {
        page,
        limit,
        totalUsers: 0,
        totalPages: 0,
        hasNext: false,
        hasPrev: page > 1,
      },
      stats: { totalTokens: 0, totalCost: 0, uniqueUsers: 0 },
      period,
      sortBy,
    };
  }
  const totalUsers = Number(row.totalUsers) || 0;
  const totalPages = Math.ceil(totalUsers / limit);
  return {
    users: parseLeaderboardUsers(row.users),
    pagination: {
      page,
      limit,
      totalUsers,
      totalPages,
      hasNext: page < totalPages,
      hasPrev: page > 1,
    },
    stats: {
      totalTokens: Number(row.totalTokens) || 0,
      totalCost: Number(row.totalCost) || 0,
      uniqueUsers: Number(row.uniqueUsers) || 0,
    },
    period,
    sortBy,
  };
}

function likeAny(
  column: ReturnType<typeof sql>,
  values: string[],
): ReturnType<typeof sql> {
  if (values.length === 0) return sql`TRUE`;
  const patterns = values.map((value) => `%${escapeLeaderboardLike(value)}%`);
  return sql`(${sql.join(
    patterns.map((pattern) => sql`LOWER(${column}) LIKE ${pattern} ESCAPE '!'`),
    sql` OR `,
  )})`;
}

function userTextCondition(text: string): ReturnType<typeof sql> {
  if (!text) return sql`TRUE`;
  const pattern = `%${escapeLeaderboardLike(text.toLowerCase())}%`;
  return sql`(LOWER(username) LIKE ${pattern} ESCAPE '!' OR LOWER(COALESCE(display_name, '')) LIKE ${pattern} ESCAPE '!')`;
}

/**
 * A scoped search never ranks a user under a client or model they hid, which
 * would name it. Unscoped boards keep every total as submitted.
 */
function visibleDirectiveMatch(usesModels: boolean): ReturnType<typeof sql> {
  const hidden = sql`u.hidden_usage`;
  const client = sql`NOT ${isHiddenClientSql(hidden, sql`client.key`)}`;
  return usesModels
    ? sql`${client} AND NOT ${isHiddenModelSql(hidden, sql`model.key`)}`
    : client;
}

function escapeLeaderboardLike(value: string): string {
  return value.replace(/[!%_]/g, "!$&");
}

function normalizeDirectiveValues(values: string[]): string[] {
  return Array.from(new Set(values.map((value) => value.toLowerCase()))).sort();
}

function resultQuery(
  base: ReturnType<typeof sql>,
  page: number,
  limit: number,
  sortBy: SortBy,
  text: string,
  sequentialRanks: boolean,
  exactUsername?: string,
  statsBase?: ReturnType<typeof sql>,
): ReturnType<typeof sql> {
  const offset = (page - 1) * limit;
  const primary = sortBy === "cost" ? sql`total_cost` : sql`total_tokens`;
  const secondary = sortBy === "cost" ? sql`total_tokens` : sql`total_cost`;
  const search = userTextCondition(text);
  const statRows = statsBase ? sql`, stat_rows AS (${statsBase})` : sql``;
  const statSource = statsBase ? sql`stat_rows` : sql`aggregated`;
  return sql`
    WITH aggregated AS (${base})${statRows},
    stats AS (
      -- Hidden users are out of the headline totals as well as the ranking:
      -- three hidden accounts held 99% of all-time tokens, so counting them
      -- made the site-wide figure theirs rather than everyone else's.
      SELECT
        COALESCE(SUM(total_tokens), 0) AS total_tokens,
        COALESCE(SUM(total_cost), 0) AS total_cost,
        COUNT(*)::int AS unique_users
      FROM ${statSource}
      WHERE leaderboard_hidden = false
    ),
    rankable AS (
      SELECT aggregated.*, ${sequentialRanks ? sql`ROW_NUMBER()` : sql`RANK()`} OVER (ORDER BY ${primary} DESC${sequentialRanks ? sql`, ${secondary} DESC, LOWER(username) ASC, user_id ASC` : sql``}) AS rank
      FROM aggregated
      WHERE leaderboard_hidden = false
    ),
    filtered AS (
      SELECT rankable.*, COUNT(*) OVER () AS filtered_users
      FROM rankable
      WHERE ${exactUsername ? sql`LOWER(username) = LOWER(${exactUsername})` : search}
    ),
    paged AS (
      SELECT * FROM filtered
      ORDER BY rank ASC, ${secondary} DESC, LOWER(username) ASC, user_id ASC
      LIMIT ${limit} OFFSET ${offset}
    )
    SELECT
      COALESCE((SELECT json_agg(json_build_object('rank', rank, 'userId', user_id, 'username', username, 'displayName', display_name, 'avatarUrl', avatar_url, 'totalTokens', total_tokens, 'totalCost', total_cost) ORDER BY rank ASC, ${secondary} DESC, LOWER(username) ASC, user_id ASC) FROM paged), '[]'::json) AS users,
      COALESCE((SELECT filtered_users FROM filtered LIMIT 1), 0)::int AS "totalUsers",
      (SELECT total_tokens FROM stats) AS "totalTokens",
      (SELECT total_cost FROM stats) AS "totalCost",
      (SELECT unique_users FROM stats) AS "uniqueUsers"
  `;
}

async function fetchPeriodLeaderboardData(
  period: Exclude<Period, "all">,
  page: number,
  limit: number,
  sortBy: SortBy,
  search: string,
  range: ReportDateRange | null,
): Promise<LeaderboardData> {
  if (!range)
    return buildLeaderboardData(undefined, page, limit, period, sortBy);
  const parsed = parseSearchDirectives(search);
  let base: ReturnType<typeof sql>;

  if (!hasDirectives(parsed)) {
    base = sql`
      SELECT s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden,
        SUM(d.tokens) AS total_tokens, SUM(CAST(d.cost AS DECIMAL(18,4))) AS total_cost
      FROM daily_breakdown d
      INNER JOIN submissions s ON d.submission_id = s.id
      INNER JOIN users u ON s.user_id = u.id
      WHERE d.date >= ${range.start} AND d.date <= ${range.end}
      GROUP BY s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden
    `;
  } else {
    const clientMatch = likeAny(sql`client.key`, parsed.clients);
    const modelMatch = likeAny(sql`model.key`, parsed.models);
    const usesModels = parsed.models.length > 0;
    base = sql`
      SELECT s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden,
        SUM(CASE WHEN ${usesModels} THEN COALESCE((model.value->>'tokens')::numeric, 0) ELSE COALESCE((client.value->>'tokens')::numeric, 0) END) AS total_tokens,
        SUM(CASE WHEN ${usesModels} THEN COALESCE((model.value->>'cost')::numeric, 0) ELSE COALESCE((client.value->>'cost')::numeric, 0) END) AS total_cost
      FROM daily_breakdown d
      INNER JOIN submissions s ON d.submission_id = s.id
      INNER JOIN users u ON s.user_id = u.id
      CROSS JOIN LATERAL jsonb_each(COALESCE(d.source_breakdown, '{}'::jsonb)) AS client(key, value)
      LEFT JOIN LATERAL jsonb_each(COALESCE(client.value->'models', '{}'::jsonb)) AS model(key, value) ON ${usesModels}
      WHERE d.date >= ${range.start} AND d.date <= ${range.end}
        AND ${clientMatch} AND (${usesModels} = false OR ${modelMatch})
        AND ${visibleDirectiveMatch(usesModels)}
      GROUP BY s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden
    `;
  }
  const result = await db.execute<LeaderboardQueryResult>(
    resultQuery(base, page, limit, sortBy, parsed.text, true),
  );
  return buildLeaderboardData(result[0], page, limit, period, sortBy);
}

function scopedAllTimeAggregateQuery(
  clients: string[],
  models: string[],
): ReturnType<typeof sql> {
  const usesModels = models.length > 0;
  const selectedBreakdown = usesModels ? sql`model.value` : sql`client.value`;
  const clientMatch = likeAny(sql`client.key`, clients);
  const modelRows = usesModels
    ? sql`CROSS JOIN LATERAL jsonb_each(COALESCE(client.value->'models', '{}'::jsonb)) AS model(key, value)`
    : sql``;
  const modelFilter = usesModels
    ? sql`WHERE ${likeAny(sql`model.key`, models)} AND NOT ${isHiddenModelSql(sql`u.hidden_usage`, sql`model.key`)}`
    : sql``;

  return sql`
    SELECT
      s.user_id AS "userId",
      SUM(COALESCE((${selectedBreakdown}->>'tokens')::numeric, 0))::text AS "totalTokens",
      SUM(COALESCE((${selectedBreakdown}->>'cost')::numeric, 0))::text AS "totalCost"
    FROM daily_breakdown d
    INNER JOIN submissions s ON d.submission_id = s.id
    INNER JOIN users u ON s.user_id = u.id
    CROSS JOIN LATERAL (
      SELECT client.key, client.value
      FROM jsonb_each(COALESCE(d.source_breakdown, '{}'::jsonb)) AS client(key, value)
      WHERE ${clientMatch} AND NOT ${isHiddenClientSql(sql`u.hidden_usage`, sql`client.key`)}
    ) AS client
    ${modelRows}
    ${modelFilter}
    GROUP BY s.user_id
  `;
}

async function fetchScopedAllTimeAggregateRows(
  clients: string[],
  models: string[],
): Promise<ScopedAllTimeAggregateRow[]> {
  return db.execute<ScopedAllTimeAggregateRow>(
    scopedAllTimeAggregateQuery(clients, models),
  );
}

async function fetchScopedAllTimeAggregateCachePayload(
  clients: string[],
  models: string[],
): Promise<ScopedAllTimeAggregateCachePayload> {
  const rows = await fetchScopedAllTimeAggregateRows(clients, models);
  const serialized = JSON.stringify(rows);
  // Keep Next's incremental-cache entry comfortably below its per-entry size guard.
  if (new TextEncoder().encode(serialized).byteLength > SCOPED_ALL_TIME_CACHE_MAX_BYTES) {
    return { kind: "oversized" };
  }
  return { kind: "rows", rows };
}

function getCachedScopedAllTimeAggregate(
  clients: string[],
  models: string[],
): Promise<ScopedAllTimeAggregateCachePayload> {
  return unstable_cache(
    () => fetchScopedAllTimeAggregateCachePayload(clients, models),
    [`leaderboard:all:scoped:${JSON.stringify([clients, models])}`],
    { tags: ["leaderboard", "leaderboard:all"], revalidate: 300 },
  )();
}

function scopedAllTimeDirectBase(
  clients: string[],
  models: string[],
): ReturnType<typeof sql> {
  const aggregate = scopedAllTimeAggregateQuery(clients, models);
  return sql`
    SELECT
      scoped."userId" AS user_id,
      u.username,
      u.display_name,
      u.avatar_url,
      u.leaderboard_hidden,
      scoped."totalTokens"::numeric AS total_tokens,
      scoped."totalCost"::numeric AS total_cost
    FROM (${aggregate}) AS scoped
    INNER JOIN users u ON scoped."userId" = u.id
  `;
}

function scopedAllTimeCachedBase(rows: ScopedAllTimeAggregateRow[]): ReturnType<typeof sql> {
  return sql`
    SELECT
      scoped."userId" AS user_id,
      u.username,
      u.display_name,
      u.avatar_url,
      u.leaderboard_hidden,
      scoped."totalTokens" AS total_tokens,
      scoped."totalCost" AS total_cost
    FROM jsonb_to_recordset(${JSON.stringify(rows)}::jsonb)
      AS scoped("userId" uuid, "totalTokens" numeric, "totalCost" numeric)
    INNER JOIN users u ON scoped."userId" = u.id
  `;
}

async function fetchAllTimeLeaderboardData(
  page: number,
  limit: number,
  sortBy: SortBy,
  search: string,
): Promise<LeaderboardData> {
  const parsed = parseSearchDirectives(search);
  const globalStatsBase = sql`
    SELECT s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden,
      SUM(s.total_tokens) AS total_tokens, SUM(CAST(s.total_cost AS DECIMAL(18,4))) AS total_cost
    FROM submissions s
    INNER JOIN users u ON s.user_id = u.id
    GROUP BY s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden
  `;
  let base = globalStatsBase;

  if (hasDirectives(parsed)) {
    const clients = normalizeDirectiveValues(parsed.clients);
    const models = normalizeDirectiveValues(parsed.models);
    const scopedPayload = await getCachedScopedAllTimeAggregate(clients, models);
    base = scopedPayload.kind === "rows"
      ? scopedAllTimeCachedBase(scopedPayload.rows)
      : scopedAllTimeDirectBase(clients, models);
  }
  const result = await db.execute<LeaderboardQueryResult>(
    resultQuery(
      base,
      page,
      limit,
      sortBy,
      parsed.text,
      false,
      undefined,
      globalStatsBase,
    ),
  );
  return buildLeaderboardData(result[0], page, limit, "all", sortBy);
}

async function fetchLeaderboardData(
  period: Period,
  page: number,
  limit: number,
  sortBy: SortBy,
  search: string,
  range: ReportDateRange | null,
): Promise<LeaderboardData> {
  return period === "all"
    ? fetchAllTimeLeaderboardData(page, limit, sortBy, search)
    : fetchPeriodLeaderboardData(
        period,
        page,
        limit,
        sortBy,
        search,
        range,
      );
}

export function getLeaderboardData(
  period: Period = "all",
  page: number = 1,
  limit: number = 50,
  sortBy: SortBy = "tokens",
  search: string = "",
  customFrom?: string,
  customTo?: string,
): Promise<LeaderboardData> {
  const range = getLeaderboardDateRange(period, new Date(), customFrom, customTo);
  const rangeKey = range ? `${range.start}:${range.end}` : "all";
  const cacheKey =
    period === "custom"
      ? `leaderboard:custom:${customFrom}:${customTo}:${page}:${limit}:${sortBy}:${search}`
      : `leaderboard:${period}:${page}:${limit}:${sortBy}:${search}`;
  return unstable_cache(
    () =>
      fetchLeaderboardData(
        period,
        page,
        limit,
        sortBy,
        search,
        range,
      ),
    [cacheKey, rangeKey],
    { tags: ["leaderboard", `leaderboard:${period}`], revalidate: 300 },
  )();
}

async function fetchUserRank(
  username: string,
  period: Period,
  sortBy: SortBy,
  range: ReportDateRange | null,
): Promise<LeaderboardUser | null> {
  if (period !== "all") {
    if (!range) return null;
    const base = sql`
      SELECT s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden,
        SUM(d.tokens) AS total_tokens, SUM(CAST(d.cost AS DECIMAL(18,4))) AS total_cost
      FROM daily_breakdown d
      INNER JOIN submissions s ON d.submission_id = s.id
      INNER JOIN users u ON s.user_id = u.id
      WHERE d.date >= ${range.start} AND d.date <= ${range.end}
      GROUP BY s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden
    `;
    const result = await db.execute<LeaderboardQueryResult>(
      resultQuery(base, 1, 1, sortBy, "", true, username),
    );
    return result[0]
      ? (parseLeaderboardUsers(result[0].users)[0] ?? null)
      : null;
  }
  const userResult = await db
    .select({
      id: users.id,
      username: users.username,
      displayName: users.displayName,
      avatarUrl: users.avatarUrl,
      leaderboardHidden: users.leaderboardHidden,
    })
    .from(users)
    .where(usernameEqualsIgnoreCase(username))
    .limit(USERNAME_LOOKUP_LIMIT);
  const user = getSingleUsernameMatch(userResult, username);
  if (!user || user.leaderboardHidden) return null;
  const base = sql`
        SELECT s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden,
          SUM(s.total_tokens) AS total_tokens, SUM(CAST(s.total_cost AS DECIMAL(18,4))) AS total_cost
        FROM submissions s INNER JOIN users u ON s.user_id = u.id
        GROUP BY s.user_id, u.username, u.display_name, u.avatar_url, u.leaderboard_hidden
      `;
  const result = await db.execute<LeaderboardQueryResult>(
    resultQuery(base, 1, 1, sortBy, "", false, user.username),
  );
  return result[0] ? (parseLeaderboardUsers(result[0].users)[0] ?? null) : null;
}

export function getUserRank(
  username: string,
  period: Period = "all",
  sortBy: SortBy = "tokens",
  customFrom?: string,
  customTo?: string,
): Promise<LeaderboardUser | null> {
  const range = getLeaderboardDateRange(period, new Date(), customFrom, customTo);
  const rangeKey = range ? `${range.start}:${range.end}` : "all";
  const usernameCacheKey = normalizeUsernameCacheKey(username);
  const periodKey =
    period === "custom" ? `custom:${customFrom}:${customTo}` : period;
  return unstable_cache(
    () => fetchUserRank(username, period, sortBy, range),
    [`user-rank:${usernameCacheKey}:${periodKey}:${sortBy}`, rangeKey],
    {
      tags: ["leaderboard", "user-rank", `user-rank:${usernameCacheKey}`],
      revalidate: 300,
    },
  )();
}
