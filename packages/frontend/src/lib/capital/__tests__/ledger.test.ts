import { existsSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import nextConfig from "../../../../next.config";
import { CAPITAL_REDIRECTS } from "@/lib/capital/redirects";
import { capitalSitemapEntries } from "@/lib/capital/sitemap";
import { ledger, total } from "@/lib/capital/ledger";
import { getOrgProfile } from "@/lib/capital/ledger/profile";
import { companySlugForLab } from "@/lib/companyLinks";

describe("ledger views", () => {
  it("counts Amazon's April 2026 $5B once: inside Series H, never on its own", () => {
    const amazon = ledger.getEvent("anthropic-amazon-2026-04")!;
    const investment = amazon.amounts.find((a) => a.amount.id === "investment")!;
    expect(investment.amount.includedIn).toBe("evt_anthropic_series_h_2026");
    expect(investment.skipped).toBe("included_in");
    const series = ledger.getEvent("anthropic-series-h-2026")!;
    const all = [...amazon.amounts, ...series.amounts].map((a) => a.amount).filter((a) => a.measure === "equity_investment");
    // Amazon's $5B (included in Series H), the $15B and Amazon's $5B inside Series H (parts of the $65B): nothing new to add.
    expect(total(all, { measure: "equity_investment", currency: "USD" }).value).toBeNull();
    const equity = ledger.equityRaised("org_anthropic").totals.find((t) => t.currency === "USD")!;
    expect(equity.counted.every((a) => a.measure === "equity_raised" && a.status === "closed")).toBe(true);
    expect(equity.counted.some((a) => a.value === 65_000_000_000)).toBe(true);
  });

  it("routes financing to rounds and deals to deal pages", () => {
    expect(ledger.getEvent("anthropic-series-h-2026")!.href).toBe("/capital/rounds/anthropic-series-h-2026");
    expect(ledger.getEvent("akamai-anthropic-2026")!.href).toBe("/capital/deals/akamai-anthropic-2026");
    expect(ledger.getEvent("crusoe-form-d-2026")!.href).toBe("/capital/rounds/crusoe-form-d-2026");
    expect(ledger.getEvent("xai-spacex-merger-2026")!.isCompute).toBe(false);
    expect(ledger.getEvent("terawulf-anthropic-lease-2026")!.isCompute).toBe(true);
  });

  it("computes a step-up only between sourced valuations", () => {
    for (const e of ledger.getEvents()) {
      const step = ledger.stepUp(e);
      if (!step) continue;
      expect(step.ratio).toBeCloseTo(e.valuation!.amount.value! / step.previous.valuation!.amount.value!, 10);
      expect(step.previous.date < e.date).toBe(true);
    }
  });

  it("gives each organization in an event one page", () => {
    const orgs = ledger.getOrgs();
    expect(new Set(orgs.map(({ href }) => href)).size).toBe(orgs.length);
    for (const org of orgs) expect(getOrgProfile(org).indexable, org.name).toBe(ledger.getEventsOf(org.id).some((e) => e.primary));
    // NVIDIA is a company that also invests.
    expect(orgs.find(({ slug }) => slug === "nvidia")!.href).toBe("/capital/companies/nvidia");
    expect(orgs.find(({ slug }) => slug === "sequoia-capital")!.href).toBe("/capital/investors/sequoia-capital");
    expect(orgs.some(({ slug }) => slug === "deepseek")).toBe(false);
  });
});

describe("lab links", () => {
  it("maps Tokscale lab slugs to company pages through orgs.json", () => {
    expect(companySlugForLab("anthropic")).toBe("anthropic");
    expect(companySlugForLab("google")).toBe("alphabet");
    expect(companySlugForLab("xai")).toBe("xai");
    expect(companySlugForLab("mistral")).toBe("mistral-ai");
    expect(companySlugForLab("openai")).toBe("openai");
    // No round or deal names it, so it has no page.
    expect(companySlugForLab("moonshot-ai")).toBeNull();
    expect(companySlugForLab("stepfun")).toBeNull();
    expect(companySlugForLab(null)).toBeNull();
  });
});

describe("old capital URLs", () => {
  const app = path.join(process.cwd(), "src/app/(main)");
  const live = new Set(ledger.getOrgs().map(({ href }) => href));

  it.each([
    ["/capital/companies", "/capital"],
    ["/capital/rounds", "/capital"],
    ["/capital/spending", "/capital"],
    ["/capital/sectors/:slug", "/capital"],
    ["/capital/investors/:slug/13f/:path*", "/capital"],
    ["/capital/investors/nvidia", "/capital/companies/nvidia"],
    ["/capital/companies/netflix", "/capital"],
  ])("send %s to %s", (source, destination) => {
    expect(CAPITAL_REDIRECTS).toContainEqual({ source, destination, permanent: true });
  });

  it("are not kept by browsers for a company that may still get a page", () => {
    expect(CAPITAL_REDIRECTS.find(({ source }) => source === "/capital/companies/deepseek")?.permanent).toBe(false);
  });

  it("never hide a page, and lead to one", () => {
    for (const { source, destination } of CAPITAL_REDIRECTS) {
      expect(live.has(source), source).toBe(false);
      expect(existsSync(path.join(app, source.replace(":slug", "[slug]"), "page.tsx")), source).toBe(false);
      expect(destination === "/capital" || live.has(destination), destination).toBe(true);
    }
  });

  it("cover every organization without a page", () => {
    const sources = new Set(CAPITAL_REDIRECTS.map(({ source }) => source));
    for (const org of ledger.content.orgs.values()) {
      for (const kind of org.kinds) {
        const url = `/capital/${kind === "company" ? "companies" : "investors"}/${org.slug}`;
        expect(live.has(url) || sources.has(url), url).toBe(true);
      }
    }
  });

  it("are served by next.config", async () => {
    const redirects = await nextConfig.redirects!();
    for (const r of CAPITAL_REDIRECTS) expect(redirects).toContainEqual(r);
  });
});

describe("capital sitemap", () => {
  it("lists each page once and leaves out the ones without a primary source", () => {
    const paths = capitalSitemapEntries().map(({ url }) => new URL(url).pathname);
    const pages = [...ledger.getEvents().filter((e) => e.indexable), ...ledger.getOrgs().filter((org) => getOrgProfile(org).indexable)];
    expect(paths.sort()).toEqual(["/capital", "/capital/methodology", ...pages.map(({ href }) => href)].sort());
    expect(new Set(paths).size).toBe(paths.length);
    expect(paths).toContain("/capital/deals/cerebras-openai-2025");
  });
});

describe("event display", () => {
  it("leads a Form D with the amount sold, not the total offering size", () => {
    const crusoe = ledger.getEvent("crusoe-form-d-2026")!;
    expect(crusoe.headline?.amount?.amount.measure).toBe("form_d_amount_sold");
    expect(crusoe.headline?.amount?.amount.value).toBe(3_108_543_889);
  });
});
