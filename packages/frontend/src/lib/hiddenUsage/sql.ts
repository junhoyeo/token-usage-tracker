import { sql, type SQL } from "drizzle-orm";
import { HIDDEN_USAGE_CLIENT_ALIASES } from "./index";

/**
 * SQL counterparts of the matching rules in `./index.ts`: predicates on one
 * `source_breakdown` cell, for queries that already expand the JSON and must
 * not list a hidden client or model by name. They take the hide list as an
 * expression (normally `u.hidden_usage`); a NULL list makes them false.
 *
 * Composed with plain `sql` templates only (no `sql.join` or `sql.raw`), so
 * the unit suites' template-recording `sql` mocks can render them.
 */

/** Client key normalized like `normalizeHiddenClientKey`: trimmed, lowercased, aliases folded. */
export function normalizedClientKeySql(clientKey: SQL): SQL {
  const lowered = sql`lower(btrim(${clientKey}))`;
  return Object.entries(HIDDEN_USAGE_CLIENT_ALIASES).reduce(
    (expression, [from, to]) =>
      sql`(CASE WHEN ${lowered} = ${from}::text THEN ${to}::text ELSE ${expression} END)`,
    lowered,
  );
}

export function isHiddenClientSql(hidden: SQL, clientKey: SQL): SQL {
  return sql`COALESCE((${hidden}->'clients') ? ${normalizedClientKeySql(clientKey)}::text, false)`;
}

export function isHiddenModelSql(hidden: SQL, modelKey: SQL): SQL {
  return sql`COALESCE((${hidden}->'models') ? (${modelKey})::text, false)`;
}

/** True when either the cell's client or its model is hidden. */
export function isHiddenCellSql(hidden: SQL, clientKey: SQL, modelKey: SQL): SQL {
  return sql`(${isHiddenClientSql(hidden, clientKey)} OR ${isHiddenModelSql(hidden, modelKey)})`;
}

/**
 * The model cells of one client entry, as a jsonb object: its `models` map,
 * or the entry itself keyed by its legacy `modelId` (`unknown` when unnamed).
 * MODEL_CELLS in lib/explore/db.ts is built on it, so explore and the hide
 * list agree on what a model is. `'unknown'` is UNKNOWN_MODEL_KEY, written as a
 * literal so the explore queries bind the same parameters as before.
 */
export function modelCellsSql(clientValue: SQL): SQL {
  return sql`(CASE
    WHEN jsonb_typeof(${clientValue}->'models') = 'object' AND ${clientValue}->'models' <> '{}'::jsonb
      THEN ${clientValue}->'models'
    ELSE jsonb_build_object(COALESCE(NULLIF(${clientValue}->>'modelId', ''), 'unknown'), ${clientValue})
  END)`;
}
