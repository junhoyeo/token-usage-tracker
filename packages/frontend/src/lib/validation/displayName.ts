import { z } from "zod";

// Keeps custom display names compact across profiles, leaderboards, and SVG
// embeds while staying well within users.display_name varchar(255).
export const DISPLAY_NAME_MAX_LENGTH = 120;
const DISPLAY_NAME_CONTROL_CHARS = /\p{C}/u;

export function validateDisplayName(name: string): string | null {
  if (name.length > DISPLAY_NAME_MAX_LENGTH) {
    return `Display name must be ${DISPLAY_NAME_MAX_LENGTH} characters or fewer`;
  }
  if (DISPLAY_NAME_CONTROL_CHARS.test(name)) {
    return "Display name must not contain control characters";
  }
  return null;
}

export const UpdateProfileDisplayNameSchema = z.object({
  displayName: z
    .union([z.string(), z.null()])
    .transform((value) => {
      if (value == null) return null;
      const trimmed = value.trim();
      return trimmed === "" ? null : trimmed;
    })
    .refine(
      (value) => value == null || value.length <= DISPLAY_NAME_MAX_LENGTH,
      {
        message: `displayName must be ${DISPLAY_NAME_MAX_LENGTH} characters or fewer`,
      },
    )
    .refine(
      (value) => value == null || !DISPLAY_NAME_CONTROL_CHARS.test(value),
      {
        message: "displayName must not contain control characters",
      },
    ),
});
