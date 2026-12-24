import { loadPublicProfileForPage } from "@/lib/publicProfileData";
import { getWrappedStats, WRAPPED_RANGE, type WrappedStats } from "./stats";

type WrappedResult =
  | { kind: "data"; stats: WrappedStats }
  | { kind: "redirect"; username: string; status: 307 | 308 }
  | { kind: "empty"; username: string }
  | { kind: "notFound" };

export async function loadWrapped(username: string): Promise<WrappedResult> {
  const result = await loadPublicProfileForPage(username, "custom", WRAPPED_RANGE);
  if (result.kind === "redirect") return result;
  if (result.kind === "error") {
    if (result.status >= 500) throw new Error("Failed to load public profile");
    return { kind: "notFound" };
  }
  if (result.data.stats.activeDays === 0) {
    return { kind: "empty", username: result.data.user.username };
  }
  return { kind: "data", stats: getWrappedStats(result.data) };
}
