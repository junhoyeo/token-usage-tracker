import { revalidateTag } from "next/cache";
import { normalizeUsernameCacheKey, revalidateUsernamePaths } from "@/lib/db/usernameLookup";
import { revalidateUserGroupLeaderboards } from "@/lib/groups/cache";
import { expireExploreCache } from "@/lib/explore/cache";

/**
 * Refreshes the public pages that name a user's clients and models after
 * their hide list changed: the profile, scoped leaderboard and group
 * searches, and explore. Totals and ranks do not change, so embeds, badges
 * and rank caches are left alone.
 *
 * Best-effort and called after the transaction commits; the explore revision
 * must already have been advanced inside it (`advanceExploreCacheRevision`).
 */
export async function invalidateHiddenUsageCaches(user: {
  id: string;
  username: string;
}): Promise<void> {
  // Independent steps: one failing must not skip the others.
  const steps = [
    () => expireExploreCache(),
    () => revalidateTag("leaderboard", "max"),
    () => revalidateTag(`user:${normalizeUsernameCacheKey(user.username)}`, "max"),
    () => revalidateUsernamePaths(user.username),
    () => revalidateUserGroupLeaderboards(user.id),
  ];
  for (const step of steps) {
    try {
      await step();
    } catch (error) {
      console.error("Cache invalidation failed after hidden usage change:", error);
    }
  }
}
