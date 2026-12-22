/**
 * Funding as lists and charts, for /capital, its detail pages and the home page.
 *
 * Money is drawn in cells that each stand for the same amount, so bars and marks compare by eye. A
 * cell counts in the currency its round was raised in: currencies are never converted or added.
 */
import { markBar, markColor, markMosaic, type LogoMosaic } from "@/lib/mosaic/marks";
import { financingAmount, isCompanyFinancing } from "./financing";
import { currencySymbol, formatMonthYear, formatTotal } from "./format";
import { EVENT_STATUS_LABELS } from "./labels";
import { ledger as defaultLedger, type AmountView, type EventView, type LedgerModel, type OrgView } from "./model";
import type { EventType, Measure, Role } from "./schema";
import { totalsByCurrency, type LedgerTotal } from "./total";

/** Money one company raised in one event. An event with equity and debt makes two. */
export interface Raise {
  event: EventView;
  /** Who raised it. */
  org: OrgView;
  amount: AmountView;
  /** On an investor's page, what it did: "Led", "Co-led, invested $30B", "Committed up to $5B". */
  part?: string;
}

export interface FundingOrg extends Pick<OrgView, "id" | "logo" | "avatar" | "monogram"> {
  name: string;
}

export interface FundingRow {
  key: string;
  href: string;
  org: FundingOrg;
  /** "Series H", "IPO", "Debt". Null for an equity round the company did not name. */
  label: string | null;
  /** "May 2026", or "signed Nov 2026" for money that has not arrived. */
  when: string;
  amount: string;
  /** Null for less than half a cell. */
  bar: LogoMosaic | null;
  /** Post-money. Null when the company did not state it; a press report does not count. */
  valuation: string | null;
  /** The first few, leads first. */
  investors: FundingOrg[];
  investorCount: number;
  part?: string;
}

export interface FundingList {
  /** Newest first. */
  rows: FundingRow[];
  /** What one cell of a bar stands for: "$1 billion". */
  cell: string;
}

export interface FundingMark {
  mark: LogoMosaic;
  cell: string;
}

export interface BackerGrid {
  /** A column for each round with a named investor, oldest first within a company. */
  companies: Array<{ org: FundingOrg; color: string; rounds: Array<{ key: string; href: string; label: string }> }>;
  /** Most rounds first, with one role per column. */
  investors: Array<{ org: FundingOrg; href: string; roles: Array<"led" | "joined" | null> }>;
  /** Investors in fewer rounds than the grid asks for, by name. */
  others: Array<{ id: string; name: string; href: string }>;
}

export interface HomeCapital {
  year: string;
  total: string;
  /** Totals in other currencies, which `total` leaves out. */
  otherTotals: string[];
  funding: FundingList;
}

export interface CapitalOverview extends HomeCapital {
  /** What each lab raised in the year, most first. */
  labs: Array<{ org: FundingOrg; href: string; raised: string; note: string | null; mark: LogoMosaic }>;
  /** What one cell of a lab's mark stands for. */
  cell: string;
  /** Labs in the order of `labs`, then the ones without a round in the year. */
  backers: BackerGrid | null;
}

const HOME_ROWS = 6;
const INVESTOR_LIMIT = 3;
const BAR_ROWS = 3;
/** The room RoundList leaves for a bar. */
const BAR_COLUMNS = 41;
const MARK_CELLS = 1500;

const RAISED: ReadonlySet<Measure> = new Set([
  "equity_raised", "ipo_proceeds", "debt_raised", "form_d_amount_sold", "equity_investment", "investment_commitment",
]);
const STATED = new Set(["announced", "signed", "closed", "filed"]);
const LABELS: ReadonlyArray<[EventType, string]> = [
  ["ipo", "IPO"],
  ["public_offering", "Public offering"],
  ["form_d", "Form D"],
  ["strategic_investment", "Investment"],
];
const LEADS: readonly Role[] = ["lead_investor", "co_lead"];
const INVESTORS: readonly Role[] = ["investor", "strategic_investor"];

export const fundingOrg = ({ id, displayName, logo, avatar, monogram }: OrgView): FundingOrg => ({ id, name: displayName, logo, avatar, monogram });
const markSrc = (org: Pick<OrgView, "logo" | "avatar">) => org.logo ?? org.avatar;

/**
 * What a company raised in these events. It leaves out money that a later round already counts, and
 * a promise to invest that is one term of a bigger deal.
 */
export function raisesOf(org: OrgView, events: readonly EventView[]): Raise[] {
  return events
    .filter((event) => isCompanyFinancing(event.event, org.id))
    .flatMap((event) =>
      event.amounts
        .filter(({ amount, skipped }) => skipped === null && RAISED.has(amount.measure) && STATED.has(amount.status) && amount.value !== null)
        .filter(({ amount }) => !amount.to || amount.to === org.id)
        .filter(({ amount }) => event.route === "rounds" || amount.measure !== "investment_commitment")
        .map((amount) => ({ event, org, amount })),
    );
}

const PUT_IN: ReadonlySet<Measure> = new Set(["equity_investment", "investment_commitment", "debt_raised"]);

const rolesOf = (event: EventView, org: OrgView) => event.participants.find((p) => p.org === org)?.roles ?? [];
const isInvestor = (role: Role) => LEADS.includes(role) || INVESTORS.includes(role);

/** The rounds `investor` was in. Money that a later round counts is part of that round here too. */
export function investmentsOf(investor: OrgView, events: readonly EventView[]): Raise[] {
  const joined = events.flatMap((event) => {
    const amount = financingAmount(event);
    return event.issuer && event.issuer !== investor && amount && rolesOf(event, investor).some(isInvestor)
      ? [{ event, org: event.issuer, amount }]
      : [];
  });
  const countedIn = (raise: Raise) => joined.find(({ event }) => event.id === raise.amount.amount.includedIn);
  const own = ({ event }: Raise) => event.amounts.find(({ amount }) => amount.from === investor.id && PUT_IN.has(amount.measure));
  return joined
    .filter((raise) => !countedIn(raise))
    .map((raise) => {
      const earlier = joined.find((other) => countedIn(other) === raise);
      return { ...raise, part: part(raise, rolesOf(raise.event, investor), own(raise) ?? (earlier && own(earlier))) };
    });
}

function part(raise: Raise, roles: readonly Role[], own: AmountView | undefined): string {
  const lead = roles.includes("lead_investor") ? "Led" : roles.includes("co_lead") ? "Co-led" : null;
  const verb = arrived(raise) ? "invested" : raise.event.event.status === "announced" ? "announced" : "committed";
  const text = [lead, own ? `${verb} ${own.words}` : null].filter(Boolean).join(", ") || verb;
  return text.charAt(0).toUpperCase() + text.slice(1);
}

const arrived = ({ event, amount }: Raise) =>
  amount.amount.status === "closed" || event.event.status === "closed" || event.event.status === "completed";
const isDebt = ({ amount }: Raise) => amount.amount.measure === "debt_raised";
const isClosedRound = ({ event, amount }: Raise) =>
  event.event.types.includes("equity_round") && amount.amount.measure === "equity_raised" && amount.amount.status === "closed";

function label(raise: Raise): string | null {
  const { roundLabel, types } = raise.event.event;
  if (isDebt(raise)) return "Debt";
  if (roundLabel) return roundLabel;
  if (types.includes("equity_round")) return null;
  return LABELS.find(([type]) => types.includes(type))?.[1] ?? null;
}

function when(raise: Raise): string {
  const month = formatMonthYear(raise.event.date);
  return arrived(raise) ? month : `${EVENT_STATUS_LABELS[raise.event.event.status].toLowerCase()} ${month}`;
}

/** Leads first. Debt next to an equity round names only its lenders. */
function investors(raise: Raise): OrgView[] {
  const having = (roles: readonly Role[]) => raise.event.participants.filter((p) => p.roles.some((role) => roles.includes(role)));
  const lenders = isDebt(raise) ? having(["lender"]) : [];
  const besideEquity = isDebt(raise) && raise.event.event.types.includes("equity_round");
  const named = besideEquity ? lenders : [...having(LEADS), ...having(INVESTORS), ...lenders];
  return [...new Set(named.map((p) => p.org))];
}

const value = ({ amount }: Raise) => amount.amount.value!;
const byName = (a: { name: string }, b: { name: string }) => a.name.localeCompare(b.name);

/** The smallest power of ten that draws `biggest` with at most `cells` cells. */
const cellUnit = (biggest: number, cells: number) => 10 ** Math.ceil(Math.log10(biggest / cells));
const cellCount = (amount: number, unit: number) => Math.max(1, Math.round(amount / unit));

/** "$100 million", or "100 million in the round's currency" when there are several. */
function cellText(unit: number, currencies: readonly string[]): string {
  const words = unit >= 1e9 ? `${unit / 1e9} billion` : unit >= 1e6 ? `${unit / 1e6} million` : unit.toLocaleString("en-US");
  return new Set(currencies).size === 1 ? `${currencySymbol(currencies[0])}${words}` : `${words} in the round's currency`;
}

/** Null without rows. */
export function fundingList(raises: readonly Raise[]): FundingList | null {
  if (raises.length === 0) return null;
  const unit = cellUnit(Math.max(...raises.map(value)), BAR_ROWS * BAR_COLUMNS);
  const newestFirst = [...raises].sort((a, b) => b.event.date.localeCompare(a.event.date));
  return {
    cell: cellText(unit, raises.map(({ amount }) => amount.amount.currency)),
    rows: newestFirst.map((raise) => {
      const { event, org, amount, part } = raise;
      const backers = investors(raise);
      // A deal is not a round: what someone may invest under it has no size to draw.
      const cells = event.route === "deals" && amount.amount.measure === "investment_commitment" ? 0 : Math.round(value(raise) / unit);
      const { valuation } = event;
      return {
        key: `${event.id}:${amount.amount.id}`,
        href: event.href,
        org: fundingOrg(org),
        label: label(raise),
        when: when(raise),
        amount: amount.short,
        bar: cells > 0 ? markBar(markSrc(org), cells, BAR_ROWS) : null,
        valuation: valuation && valuation.amount.status !== "reported" && !isDebt(raise) ? valuation.short : null,
        investors: backers.slice(0, INVESTOR_LIMIT).map(fundingOrg),
        investorCount: backers.length,
        part,
      };
    }),
  };
}

/** A company's mark, drawn with one cell per amount of money. */
export function fundingMark(org: OrgView, money: { value: number; currency: string }): FundingMark {
  const unit = cellUnit(money.value, MARK_CELLS);
  return { mark: markMosaic(markSrc(org), cellCount(money.value, unit)), cell: cellText(unit, [money.currency]) };
}

/**
 * Who took part in which round, for investors in at least `minRounds` of them. Companies keep the
 * order of `raises`. Null when no round names an investor.
 */
export function backerGrid(raises: readonly Raise[], minRounds = 1): BackerGrid | null {
  const named = raises.filter((raise) => !isDebt(raise) && investors(raise).length > 0);
  if (named.length === 0) return null;
  const orgs = [...new Set(named.map(({ org }) => org))];
  const roundsOf = (org: OrgView) => named.filter((raise) => raise.org === org).sort((a, b) => a.event.date.localeCompare(b.event.date));
  const ordered = orgs.flatMap(roundsOf);
  const rows = [...new Set(ordered.flatMap(investors))].map((org) => ({
    org: fundingOrg(org),
    href: org.href,
    roles: ordered.map(({ event }) => {
      const roles = rolesOf(event, org);
      return roles.some((role) => LEADS.includes(role)) ? "led" : roles.some(isInvestor) ? "joined" : null;
    }),
  }));
  const joined = ({ roles }: (typeof rows)[number]) => roles.filter((role) => role !== null).length;
  const led = ({ roles }: (typeof rows)[number]) => roles.filter((role) => role === "led").length;
  return {
    companies: orgs.map((org) => ({
      org: fundingOrg(org),
      color: markColor(markSrc(org)),
      rounds: roundsOf(org).map(({ event, amount }) => ({
        key: `${event.id}:${amount.amount.id}`,
        href: event.href,
        label: event.event.roundLabel ?? formatMonthYear(event.date),
      })),
    })),
    investors: rows
      .filter((row) => joined(row) >= minRounds)
      .sort((a, b) => joined(b) - joined(a) || led(b) - led(a) || byName(a.org, b.org)),
    others: rows
      .filter((row) => joined(row) < minRounds)
      .map(({ org: { id, name }, href }) => ({ id, name, href }))
      .sort(byName),
  };
}

/** Equity and IPO money of AI labs. Their loans and notes are on their own pages. */
function labRaises(ledger: LedgerModel): Raise[] {
  return ledger
    .getOrgs()
    .filter(({ org }) => org.categories.includes("ai-lab"))
    .flatMap((org) => raisesOf(org, ledger.getEvents()))
    .filter((raise) => !isDebt(raise));
}

const equityTotals = (raises: readonly Raise[]): Array<LedgerTotal & { value: number }> =>
  totalsByCurrency(raises.map(({ amount }) => amount.amount), "equity_raised").filter(
    (total): total is LedgerTotal & { value: number } => total.value !== null,
  );

/** The closed equity rounds of the latest year that has one. */
function latestYear(raises: readonly Raise[]) {
  const closed = raises.filter(isClosedRound).sort((a, b) => b.event.date.localeCompare(a.event.date));
  const year = closed[0]?.event.date.slice(0, 4);
  if (!year) return null;
  const rounds = closed.filter(({ event }) => event.date.startsWith(year));
  const [total, ...others] = equityTotals(rounds);
  return { rounds, year, total: formatTotal(total), otherTotals: others.map(formatTotal) };
}

export function getHomeCapital(ledger: LedgerModel = defaultLedger): HomeCapital | null {
  const latest = latestYear(labRaises(ledger));
  if (!latest) return null;
  const { rounds, ...totals } = latest;
  return { ...totals, funding: fundingList(rounds.slice(0, HOME_ROWS))! };
}

export function getCapitalOverview(ledger: LedgerModel = defaultLedger): CapitalOverview | null {
  const raises = labRaises(ledger);
  const latest = latestYear(raises);
  if (!latest) return null;
  const { rounds, ...totals } = latest;
  const labs = [...new Set(rounds.map(({ org }) => org))]
    .flatMap((org) => equityTotals(rounds.filter((raise) => raise.org === org)).map((total) => ({ org, total })))
    .sort((a, b) => b.total.value - a.total.value);
  const rank = ({ org }: Raise) => (labs.findIndex((lab) => lab.org === org) + labs.length + 1) % (labs.length + 1);
  const unit = cellUnit(labs[0].total.value, MARK_CELLS);
  return {
    ...totals,
    cell: cellText(unit, labs.map(({ total }) => total.currency)),
    labs: labs.map(({ org, total }) => {
      const valuation = rounds.find((raise) => raise.org === org && raise.event.valuation && raise.event.valuation.amount.status !== "reported");
      return {
        org: fundingOrg(org),
        href: org.href,
        raised: formatTotal(total),
        note: valuation ? `${valuation.event.valuation!.short} valuation` : org.org.status === "subsidiary" ? org.statusText : null,
        mark: markMosaic(markSrc(org), cellCount(total.value, unit)),
      };
    }),
    funding: fundingList(raises)!,
    backers: backerGrid([...raises].sort((a, b) => rank(a) - rank(b)), 2),
  };
}
