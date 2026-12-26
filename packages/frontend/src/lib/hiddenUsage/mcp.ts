import { MAX_HIDDEN_USAGE_KEY_LENGTH } from "./index";

/** Owner preferences in users.hidden_usage.mcp, independent of the latest submission. */
export interface McpVisibility {
  hideAll: boolean;
  hidden: string[];
}

export function mcpNameKey(name: string): string {
  return name.trim().toLowerCase();
}

export function normalizeMcpVisibility(value: McpVisibility): McpVisibility {
  return {
    hideAll: value.hideAll,
    hidden: [...new Set(value.hidden.map(mcpNameKey).filter(Boolean))].sort(),
  };
}

export function parseMcpVisibility(stored: unknown): McpVisibility {
  // A corrupt preference must not make a previously private list public.
  const closed = { hideAll: true, hidden: [] };
  if (typeof stored === "string") {
    try {
      stored = JSON.parse(stored);
    } catch {
      return closed;
    }
  }
  if (stored == null) return { hideAll: false, hidden: [] };
  if (typeof stored !== "object" || Array.isArray(stored)) return closed;
  if (!("mcp" in stored)) return { hideAll: false, hidden: [] };
  const policy = stored.mcp;
  if (
    !policy || typeof policy !== "object" ||
    !("hideAll" in policy) || typeof policy.hideAll !== "boolean" ||
    !("hidden" in policy) || !Array.isArray(policy.hidden) ||
    !policy.hidden.every((name) => typeof name === "string")
  ) return closed;
  return normalizeMcpVisibility({ hideAll: policy.hideAll, hidden: policy.hidden });
}

/** Do not publish a legacy name the settings form cannot represent or hide. */
export function submittedMcpNames(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const names = new Map<string, string>();
  for (const raw of value) {
    if (typeof raw !== "string") continue;
    const name = raw.trim();
    const key = mcpNameKey(name);
    if (!key || key.length > MAX_HIDDEN_USAGE_KEY_LENGTH || /\p{C}/u.test(name)) continue;
    if (!names.has(key)) names.set(key, name);
  }
  return [...names.values()];
}

export function filterMcpServers(value: unknown, ...policies: McpVisibility[]): string[] {
  if (policies.some((policy) => policy.hideAll)) return [];
  const hidden = new Set(policies.flatMap((policy) => policy.hidden));
  return submittedMcpNames(value).filter((name) => !hidden.has(mcpNameKey(name)));
}
