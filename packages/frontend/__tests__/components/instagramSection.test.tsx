import { renderToStaticMarkup } from "react-dom/server";
import { existsSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { INSTAGRAM_POST, InstagramSection } from "@/components/home/InstagramSection";
import { TOKSCALE_INSTAGRAM_URL } from "@/lib/community";

describe("home Instagram section", () => {
  it("links the post and the account, and the card image is vendored", () => {
    const markup = renderToStaticMarkup(<InstagramSection />);
    expect(markup).toContain(`href="${TOKSCALE_INSTAGRAM_URL}"`);
    expect(markup).toContain("Follow @tokscaleai");
    expect(INSTAGRAM_POST.href).toMatch(/^https:\/\/www\.instagram\.com\/(p|reel)\/[\w-]+\/$/);
    expect(markup).toContain(`href="${INSTAGRAM_POST.href}"`);
    expect(existsSync(path.join(process.cwd(), "public", INSTAGRAM_POST.image))).toBe(true);
  });
});
