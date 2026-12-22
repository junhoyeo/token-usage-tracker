import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { OrgTile } from "@/components/capital/OrgTile";
import { ledger } from "@/lib/capital/ledger";

const ORGS_DIR = path.join(process.cwd(), "public", "assets", "v2", "orgs");
const sources = JSON.parse(readFileSync(path.join(ORGS_DIR, "SOURCES.json"), "utf8")) as {
  orgs: Record<string, { name: string; source: string; page: string; image: string; fetched: string }>;
};
const orgs = [...ledger.content.orgs.values()];

describe("org avatars", () => {
  it("vendors every avatar and records where it came from", () => {
    const withAvatar = orgs.filter((org) => org.avatar);
    expect(withAvatar.length).toBeGreaterThan(40);
    for (const org of withAvatar) {
      expect(org.avatar).toBe(`/assets/v2/orgs/${org.slug}.webp`);
      expect(existsSync(path.join(process.cwd(), "public", org.avatar!)), org.slug).toBe(true);
      const source = sources.orgs[org.slug];
      expect(source, org.slug).toBeDefined();
      expect(source.page).toMatch(/^https:\/\/[a-z0-9.-]+\//);
      expect(source.image).toMatch(/^https:\/\//);
    }
    // No stray files or provenance entries without an org.
    const slugs = new Set(withAvatar.map((org) => org.slug));
    expect(Object.keys(sources.orgs).filter((slug) => !slugs.has(slug))).toEqual([]);
  });

  it("keeps the vendored lab glyph where one exists", () => {
    expect(orgs.filter((org) => org.logo && org.avatar).map((org) => org.slug)).toEqual([]);
  });

  it("renders the glyph, then the avatar, then the monogram", () => {
    const tile = (org: { logo: string | null; avatar: string | null }) => OrgTile({ org: { ...org, monogram: "TM" }, size: 40 }).props.children;
    const [logo, avatar] = ["/assets/v2/models/openai.svg", "/assets/v2/orgs/sequoia-capital.webp"];
    expect(tile({ logo, avatar }).props).toMatchObject({ src: logo, width: 25 });
    expect(tile({ logo: null, avatar }).props).toMatchObject({ src: avatar, width: 40 });
    expect(tile({ logo: null, avatar: null })).toBe("TM");
  });
});
