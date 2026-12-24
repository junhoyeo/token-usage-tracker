import { describe, expect, it } from "vitest";
import { formatTotal, ledger, type LedgerModel } from "@/lib/capital/ledger";
import { getHomeCapital } from "@/lib/capital/ledger/home";

/** Cells of a mosaic path: the lengths of its horizontal lines. */
const cells = (path: string) => [...path.matchAll(/h(\d+)/g)].reduce((sum, [, length]) => sum + Number(length), 0);

const home = getHomeCapital()!;

describe("home capital", () => {
  it("shows the same totals as /capital, one per currency", () => {
    const totals = ledger.equityYtd(home.year).map(formatTotal);
    expect([home.total, ...home.otherTotals]).toEqual(totals);
  });

  it("lists the closed equity rounds of AI labs in the year, newest first", () => {
    const rounds = home.rounds.map(({ id }) => ledger.getRounds().find((round) => round.id === id)!);
    expect(rounds.length).toBeGreaterThan(0);
    for (const round of rounds) {
      expect(round.date.startsWith(home.year), round.title).toBe(true);
      expect(round.issuer?.org.categories).toContain("ai-lab");
      expect(round.amounts.some(({ amount }) => amount.measure === "equity_raised" && amount.status === "closed")).toBe(true);
    }
    expect(rounds.map((round) => round.date)).toEqual(rounds.map((round) => round.date).sort().reverse());
  });

  it("draws bars at one scale that fits the biggest round", () => {
    const billions = (id: string) => {
      const round = ledger.getRounds().find((r) => r.id === id)!;
      return round.amounts.find(({ amount }) => amount.measure === "equity_raised")!.amount.value! / 1e9;
    };
    for (const { id, bar } of home.rounds) {
      expect(cells(bar.cells)).toBe(Math.max(1, Math.round(billions(id) / home.billionsPerCell)));
      expect(bar.columns).toBeLessThanOrEqual(41);
    }
  });

  it("leaves out a valuation that only the press reported", () => {
    const stated = ledger.getRounds().find((round) => round.id === home.rounds.find(({ valuation }) => valuation)!.id)!;
    const valuation = { ...stated.valuation!, amount: { ...stated.valuation!.amount, status: "reported" as const } };
    const model: LedgerModel = {
      ...ledger,
      getRounds: () => ledger.getRounds().map((round) => (round.id === stated.id ? { ...round, valuation } : round)),
    };
    expect(getHomeCapital(model)!.rounds.find(({ id }) => id === stated.id)!.valuation).toBeNull();
  });

  it("names lead investors first and shows the stated valuation", () => {
    for (const { id, investors, investorCount, valuation } of home.rounds) {
      const round = ledger.getRounds().find((r) => r.id === id)!;
      const leads = round.participants.filter((p) => p.roles.includes("lead_investor") || p.roles.includes("co_lead"));
      const shownLeads = Math.min(leads.length, investors.length);
      expect(investors.slice(0, shownLeads).map((org) => org.id)).toEqual(leads.slice(0, shownLeads).map((p) => p.org.id));
      expect(investorCount).toBeGreaterThanOrEqual(investors.length);
      expect(valuation).toBe(round.valuation?.short ?? null);
    }
  });
});
