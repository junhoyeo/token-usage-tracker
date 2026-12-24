import { sql } from "drizzle-orm";
import { db } from "@/lib/db";
import { ExploreRevisionChanged } from "./revision";
import type { ExplorePeriod } from "./types";

type Slot = "catalog" | ExplorePeriod;
type Reader = Pick<typeof db, "execute">;

// Next defers manifest publication. Keep a short handoff for other instances
// missing the same manifest, not another 10-minute cache behind the first one.
const HANDOFF_SECONDS = 30;
const WAIT_MS = 45_000;

/** Only called on a Next cache miss, repair or background revalidation. */
export async function refreshSnapshot<T>(
  slot: Slot,
  version: string,
  revision: string,
  compute: (reader: Reader) => Promise<T>,
): Promise<T> {
  // Previews share the production DB without running migrations. Never let a
  // branch write to (or consume) the production deployment's refresh slots.
  if (process.env.NODE_ENV === "development" || (process.env.VERCEL_ENV && process.env.VERCEL_ENV !== "production")) {
    return compute(db);
  }

  const key = `explore:${version}:${revision}:${slot}`;
  const deadline = Date.now() + WAIT_MS;
  let delay = 100;
  for (;;) {
    const result = await db.transaction(async (tx) => {
      const [lock] = await tx.execute<{ won: boolean }>(sql`
        SELECT pg_try_advisory_xact_lock(hashtextextended(${key}, 0)) AS won
      `);
      // Use a fresh READ COMMITTED snapshot after the lock attempt. All
      // followers can read a committed result without queueing on each other.
      const [row] = await tx.execute<{ payload: string | null }>(sql`
        SELECT s.payload FROM explore_cache_revision r
        LEFT JOIN explore_snapshots s ON s.revision = r.revision
          AND s.slot = ${slot} AND s.version = ${version}
          AND s.refreshed_at > clock_timestamp() - ${HANDOFF_SECONDS} * interval '1 second'
        WHERE r.id = 1 AND r.revision = ${revision}::bigint
      `);
      if (!row) throw new ExploreRevisionChanged();
      if (row.payload !== null) return { value: JSON.parse(row.payload) as T };
      if (!lock.won) return null;

      // All reads must use this same connection. Re-entering the global pool
      // while holding the lock can deadlock three independent cold loads.
      await tx.execute(sql`SET LOCAL statement_timeout = '30s'`);
      const value = await compute(tx);
      // Lock the revision only for publication, never during the scan. A
      // concurrent purge must either happen after our commit or prevent it.
      const published = await tx.execute(sql`
        INSERT INTO explore_snapshots (slot, version, revision, refreshed_at, payload)
        SELECT ${slot}, ${version}, revision, clock_timestamp(), ${JSON.stringify(value)}
        FROM explore_cache_revision WHERE id = 1 AND revision = ${revision}::bigint FOR SHARE
        ON CONFLICT (slot) DO UPDATE SET
          version = excluded.version, revision = excluded.revision,
          refreshed_at = excluded.refreshed_at, payload = excluded.payload
        RETURNING slot
      `);
      if (!published.length) throw new ExploreRevisionChanged();
      return { value };
    });
    if (result) return result.value;
    // Never occupy a connection while waiting. If the winner crashes, its
    // transaction rolls back, and one follower can take over on the next try.
    if (Date.now() >= deadline) throw new Error(`Timed out waiting for Explore ${slot} refresh`);
    await new Promise((resolve) => setTimeout(resolve, delay));
    delay = Math.min(delay * 2, 1_000);
  }
}
