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
 * Called after commit. Only client/model changes invalidate Explore's revision;
 * MCP-only changes leave leaderboards, groups and aggregate caches intact.
 */
export async function invalidateHiddenUsageCaches(user: {
  id: string;
  username: string;
  profileOnly: boolean;
}): Promise<void> {
  // Independent steps: one failing must not skip the others.
  const steps = [
    () => revalidateTag(`user:${normalizeUsernameCacheKey(user.username)}`, { expire: 0 }),
    () => revalidateUsernamePaths(user.username),
  ];
  if (!user.profileOnly) {
    steps.push(
      () => expireExploreCache(),
      () => revalidateTag("leaderboard", "max"),
      () => revalidateUserGroupLeaderboards(user.id),
    );
  }
  for (const step of steps) {
    try {
      await step();
    } catch (error) {
      console.error("Cache invalidation failed after hidden usage change:", error);
    }
  }
}
