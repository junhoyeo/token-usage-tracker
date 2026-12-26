import { createHash } from "node:crypto";
import { parseHiddenUsage } from "./index";
import { parseMcpVisibility } from "./mcp";

/** Bind owner edits and cached public profiles to the same privacy choices.
 * Parse before hashing: JSONB can reorder keys between a write and the next read.
 */
export function visibilityRevision(userId: string, stored: unknown): string {
  return createHash("sha256")
    .update(JSON.stringify([userId, parseHiddenUsage(stored), parseMcpVisibility(stored)]))
    .digest("hex");
}
