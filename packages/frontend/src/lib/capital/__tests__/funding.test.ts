import { describe, expect, it } from "vitest";
import { ledger, type EventView, type LedgerModel } from "@/lib/capital/ledger";
import { fundingList, getCapitalOverview, getHomeCapital, investmentsOf, raisesOf, type BackerGrid } from "@/lib/capital/ledger/funding";
import { getOrgProfile } from "@/lib/capital/ledger/profile";

/** Cells of a mosaic path: the lengths of its horizontal lines. */
const cells = (path: string) => [...path.matchAll(/h(\d+)/g)].reduce((sum, [, length]) => sum + Number(length), 0);
const org = (slug: string) => ledger.getOrgs().find((o) => o.slug === slug)!;
const event = (slug: string) => ledger.getEvent(slug)!;
const raised = (slug: string) => fundingList(raisesOf(org(slug), ledger.getEvents()))!.rows;
const invested = (slug: string) => fundingList(investmentsOf(org(slug), ledger.getEvents()))!.rows;
const eventOf = ({ key }: { key: string }) => ledger.getEvents().find((e) => e.id === key.split(":")[0])!;
const equity = (e: EventView) => e.amounts.find(({ amount }) => amount.measure === "equity_raised")!.amount;
const isLead = (role: string) => role === "lead_investor" || role === "co_lead";

const home = getHomeCapital()!;
const overview = getCapitalOverview()!;

/** Closed equity rounds of AI labs in the year, straight from the content. */
const closed = ledger
  .getEvents()
  .filter((e) => e.date.startsWith(home.year) && e.event.types.includes("equity_round") && e.issuer?.org.categories.includes("ai-lab"))
  .filter((e) => equity(e).status === "closed" && !equity(e).includedIn);
const sum = (rounds: EventView[], currency: string) =>
  rounds.map(equity).filter((a) => a.currency === currency).reduce((total, a) => total + a.value!, 0) / 1e9;

describe("the yearly total", () => {
  it("adds closed equity rounds inside one currency", () => {
    expect(home.total).toBe(`$${sum(closed, "USD")}B`);
    expect(home.otherTotals).toEqual([`€${sum(closed, "EUR")}B`]);
    expect([overview.total, overview.otherTotals]).toEqual([home.total, home.otherTotals]);
  });

  it("is what the marks of the labs add up to, one cell per 100 million", () => {
    expect(overview.cell).toBe("100 million in the round's currency");
    for (const lab of overview.labs) {
      const own = closed.filter((e) => e.issuer!.id === lab.org.id);
      expect(cells(lab.mark.cells), lab.org.name).toBe(Math.round(own.reduce((total, e) => total + equity(e).value!, 0) / 1e8));
    }
  });
});

describe("the list of rounds", () => {
  it("shows the closed rounds of the year on the home page, newest first", () => {
    expect(home.funding.rows.map((row) => eventOf(row).id)).toEqual(closed.map((e) => e.id));
  });

  it("shows IPOs and signed deals on /capital, but no debt", () => {
    const rows = overview.funding.rows;
    expect(rows.find((row) => eventOf(row).slug === "spacex-ipo-2026")?.label).toBe("IPO");
    expect(rows.find((row) => eventOf(row).slug === "anthropic-ipo-private-placement-2026")?.when).toBe("signed Nov 2026");
    expect(rows.some((row) => row.label === "Debt")).toBe(false);
    expect(rows.map((row) => eventOf(row).date)).toEqual(rows.map((row) => eventOf(row).date).sort().reverse());
  });

  it("draws bars at one scale that fits the biggest round", () => {
    expect(home.funding.cell).toBe("1 billion in the round's currency");
    for (const row of home.funding.rows) {
      expect(cells(row.bar!.cells)).toBe(Math.round(equity(eventOf(row)).value! / 1e9));
      expect(row.bar!.columns).toBeLessThanOrEqual(41);
    }
  });

  it("leaves out a valuation that only the press reported", () => {
    const stated = closed.find((e) => e.valuation)!;
    const valuation = { ...stated.valuation!, amount: { ...stated.valuation!.amount, status: "reported" as const } };
    const model: LedgerModel = {
      ...ledger,
      getEvents: () => ledger.getEvents().map((e) => (e.id === stated.id ? { ...e, valuation } : e)),
    };
    const rowOf = (data: typeof home) => data.funding.rows.find((row) => eventOf(row).id === stated.id)!;
    expect(rowOf(home).valuation).toBe(stated.valuation!.short);
    expect(rowOf(getHomeCapital(model)!).valuation).toBeNull();
  });

  it("names lead investors first", () => {
    for (const row of overview.funding.rows) {
      const leads = eventOf(row).participants.filter((p) => p.roles.some(isLead)).map((p) => p.org.id);
      expect(row.investors.slice(0, leads.length).map(({ id }) => id)).toEqual(leads.slice(0, row.investors.length));
      expect(row.investorCount).toBeGreaterThanOrEqual(row.investors.length);
    }
  });
});

describe("money counted once", () => {
  it("shows an investment only in the later round that includes it", () => {
    expect(raised("anthropic").map((row) => eventOf(row).slug)).not.toContain("anthropic-amazon-2026-04");
    expect(raised("openai").map((row) => eventOf(row).slug)).not.toContain("openai-funding-2026-02");
    const [amazon] = invested("amazon").filter((row) => row.org.name === "Anthropic");
    expect([eventOf(amazon).slug, amazon.part]).toEqual(["anthropic-series-h-2026", "Invested $5B"]);
    expect(invested("softbank-group").map((row) => [eventOf(row).slug, row.part])).toEqual([
      ["openai-funding-2026-03", "Co-led, invested $30B"],
      ["openai-funding-2025-03", "Committed up to $40B"],
    ]);
  });

  it("splits an event with equity and debt, and gives the debt no valuation or investors", () => {
    const rows = raised("openai").filter((row) => eventOf(row).slug === "openai-funding-2026-03");
    expect(rows.map(({ label, amount, valuation }) => [label, amount, valuation])).toEqual([
      [null, "$122B", "$852B"],
      ["Debt", "≈$4.7B", null],
    ]);
    expect(rows[1].investorCount).toBe(0);
  });

  it("lists a loan inside a compute deal for the borrower, not for the lender", () => {
    const loan = raised("cerebras").find((row) => eventOf(row).slug === "cerebras-openai-2025")!;
    expect([loan.label, loan.amount]).toEqual(["Debt", "$1B"]);
    expect(raised("openai").some((row) => eventOf(row).slug === "cerebras-openai-2025")).toBe(false);
  });
});

describe("who backs whom", () => {
  const role = (grid: BackerGrid, investor: string, round: string) => {
    const column = grid.companies.flatMap(({ rounds }) => rounds).findIndex(({ href }) => href.endsWith(`/${round}`));
    return grid.investors.find(({ org: { name } }) => name === investor)!.roles[column];
  };

  it("tells who led a round from who joined it", () => {
    const grid = overview.backers!;
    expect(role(grid, "Sequoia Capital", "anthropic-series-h-2026")).toBe("led");
    expect(role(grid, "Fidelity", "anthropic-series-h-2026")).toBe("joined");
    expect(role(grid, "Microsoft", "anthropic-series-h-2026")).toBeNull();
  });

  it("gives every investor a square per round, or a place in the list of one-timers", () => {
    const { companies, investors, others } = overview.backers!;
    const columns = companies.flatMap(({ rounds }) => rounds);
    for (const { org: { name }, roles } of investors) {
      expect(roles, name).toHaveLength(columns.length);
      expect(roles.filter(Boolean).length, name).toBeGreaterThan(1);
    }
    const named = columns.flatMap(({ href }) =>
      ledger.getEvents().find((e) => e.href === href)!.participants.filter((p) => p.roles.some((r) => isLead(r) || r.endsWith("investor"))).map((p) => p.org.id),
    );
    expect([...investors.map(({ org: { id } }) => id), ...others.map(({ id }) => id)].sort()).toEqual([...new Set(named)].sort());
  });

  it("lists only investors in the company's own rounds", () => {
    // SoftBank, NVIDIA and Amazon invested in OpenAI rounds that Microsoft also joined.
    expect(getOrgProfile(org("microsoft")).backers).toBeNull();
    expect(getOrgProfile(org("anthropic")).backers!.investors.some(({ org: { name } }) => name === "Amazon")).toBe(true);
  });
});

describe("organization pages", () => {
  it("say what was raised in closed rounds, else in the IPO", () => {
    expect(getOrgProfile(org("anthropic")).raised).toMatchObject({ text: "$111.5B", how: "in 4 closed equity rounds", cell: "$100 million" });
    expect(getOrgProfile(org("spacex")).raised).toMatchObject({ text: "$86.25B", how: "in its IPO" });
    expect(getOrgProfile(org("microsoft")).raised).toBeNull();
  });

  it("do not repeat an investment as a deal", () => {
    const { investments, deals } = getOrgProfile(org("nvidia"));
    expect(investments!.rows.some((row) => eventOf(row).slug === "openai-nvidia-2025")).toBe(true);
    expect(deals.map(({ href }) => href)).not.toContain(event("openai-nvidia-2025").href);
  });

  it("do not call a listed company's stock offering a funding round", () => {
    expect(event("oracle-stock-and-notes-2026").tag).toBe("Offering");
    expect(raised("oracle").map(({ label }) => label)).toEqual(["Public offering", "Debt"]);
    expect(raised("crusoe").map(({ label, amount }) => [label, amount])).toEqual([["Form D", "$3.11B"]]);
  });
});
