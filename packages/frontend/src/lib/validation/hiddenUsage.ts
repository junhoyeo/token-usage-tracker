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

/** Body of `PUT /api/settings/hidden-usage`: the complete hide list. */
export const UpdateHiddenUsageSchema = z
  .object({
    clients: z.array(hiddenUsageKey).max(MAX_HIDDEN_USAGE_ENTRIES),
    models: z.array(hiddenUsageKey).max(MAX_HIDDEN_USAGE_ENTRIES),
  })
  .strict();

export type UpdateHiddenUsageInput = z.infer<typeof UpdateHiddenUsageSchema>;
