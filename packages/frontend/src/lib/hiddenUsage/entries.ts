import { sql } from "drizzle-orm";
import { db } from "@/lib/db";
import { MAX_HIDDEN_USAGE_KEY_LENGTH, normalizeHiddenClientKey } from "./index";
import { modelCellsSql } from "./sql";

export interface SubmittedUsageEntry {
  key: string;
  tokens: number;
  cost: number;
}

export interface SubmittedModelEntry extends SubmittedUsageEntry {
  /** Clients the model was submitted under, by normalized client key. */
  clients: string[];
}

export interface SubmittedUsageEntries {
  clients: SubmittedUsageEntry[];
  models: SubmittedModelEntry[];
}

function byTokensThenKey(a: SubmittedUsageEntry, b: SubmittedUsageEntry): number {
  return b.tokens - a.tokens || a.key.localeCompare(b.key);
}

/**
 * Every client and model in the user's stored usage, with lifetime totals,
 * read from the stored rows without applying the hide list: the owner picks
 * what to hide from everything they submitted. Models are the same cells the
 * hide list matches (see `modelCellsSql`), and keys the list could not store
 * are left out, so every entry listed can be hidden.
 */
export async function getSubmittedUsageEntries(userId: string): Promise<SubmittedUsageEntries> {
  const rows = await db.execute<{ client: string; model: string; tokens: string; cost: string }>(sql`
    SELECT c.key AS client, m.key AS model,
      SUM(COALESCE((m.value->>'tokens')::numeric, 0))::text AS tokens,
      SUM(COALESCE((m.value->>'cost')::numeric, 0))::text AS cost
    FROM daily_breakdown d
    INNER JOIN submissions s ON s.id = d.submission_id
    CROSS JOIN LATERAL jsonb_each(
      CASE WHEN jsonb_typeof(d.source_breakdown) = 'object' THEN d.source_breakdown ELSE '{}'::jsonb END
    ) AS c(key, value)
    CROSS JOIN LATERAL jsonb_each(
      CASE WHEN jsonb_typeof(c.value) = 'object' THEN ${modelCellsSql(sql`c.value`)} ELSE '{}'::jsonb END
    ) AS m(key, value)
    WHERE s.user_id = ${userId}
    GROUP BY c.key, m.key
  `);

  const clients = new Map<string, SubmittedUsageEntry>();
  const models = new Map<string, SubmittedModelEntry>();
  // Only keys the hide list can store as-is: anything that the list would
  // trim, or that is empty or over the length limit, could never be hidden.
  const storable = (key: string) =>
    key.length > 0 && key.length <= MAX_HIDDEN_USAGE_KEY_LENGTH && key.trim() === key;
  for (const row of rows) {
    const client = normalizeHiddenClientKey(String(row.client));
    const model = String(row.model);
    const tokens = Number(row.tokens) || 0;
    const cost = Number(row.cost) || 0;

    if (storable(client)) {
      const clientEntry = clients.get(client) ?? { key: client, tokens: 0, cost: 0 };
      clientEntry.tokens += tokens;
      clientEntry.cost += cost;
      clients.set(client, clientEntry);
    }
    if (!storable(model)) continue;

    const modelEntry = models.get(model) ?? { key: model, tokens: 0, cost: 0, clients: [] };
    modelEntry.tokens += tokens;
    modelEntry.cost += cost;
    if (!modelEntry.clients.includes(client)) modelEntry.clients.push(client);
    models.set(model, modelEntry);
  }

  for (const entry of models.values()) entry.clients.sort();
  return {
    clients: Array.from(clients.values()).sort(byTokensThenKey),
    models: Array.from(models.values()).sort(byTokensThenKey),
  };
}
