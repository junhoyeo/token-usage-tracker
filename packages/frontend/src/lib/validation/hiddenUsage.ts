import { z } from "zod";
import {
  MAX_HIDDEN_USAGE_ENTRIES,
  MAX_HIDDEN_USAGE_KEY_LENGTH,
} from "@/lib/hiddenUsage";

const CONTROL_CHARS = /\p{C}/u;

const hiddenUsageKey = z
  .string()
  .trim()
  .min(1, "Entries must not be empty")
  .max(
    MAX_HIDDEN_USAGE_KEY_LENGTH,
    `Entries must be ${MAX_HIDDEN_USAGE_KEY_LENGTH} characters or fewer`,
  )
  .refine((value) => !CONTROL_CHARS.test(value), {
    message: "Entries must not contain control characters",
  });

/** Older clients omit mcp; an omitted policy is preserved under the user lock. */
export const UpdateHiddenUsageSchema = z
  .object({
    clients: z.array(hiddenUsageKey).max(MAX_HIDDEN_USAGE_ENTRIES),
    models: z.array(hiddenUsageKey).max(MAX_HIDDEN_USAGE_ENTRIES),
    revision: z.string().max(128).optional(),
    mcp: z.object({
      hideAll: z.boolean(),
      hidden: z.array(hiddenUsageKey).max(MAX_HIDDEN_USAGE_ENTRIES),
    }).strict().optional(),
  })
  .strict();

export type UpdateHiddenUsageInput = z.infer<typeof UpdateHiddenUsageSchema>;
