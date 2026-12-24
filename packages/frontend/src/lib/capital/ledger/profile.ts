/** One organization's money for its page: what it raised and from whom, what it put into others, and its deals. */
import type { LogoMosaic } from "@/lib/mosaic/marks";
import { formatMonthYear, formatTotal } from "./format";
import {
  backerGrid,
  fundingList,
  fundingMark,
  fundingOrg,
  investmentsOf,
  raisesOf,
  type BackerGrid,
  type FundingList,
  type FundingOrg,
  type Raise,
} from "./funding";
import { EVENT_STATUS_LABELS } from "./labels";
import { ledger as defaultLedger, type EventView, type LedgerModel, type OrgView, type StatementView } from "./model";

export interface Deal {
  id: string;
  href: string;
  title: string;
  /** "Compute contract, signed Nov 2026". */
  about: string;
  /** A stated amount or capacity. */
  value: string | null;
  /** The other party. */
  counterparty: FundingOrg;
}

export interface OrgProfile {
  org: OrgView;
  /** Closed equity rounds, else the IPO. */
  raised: { text: string; how: string; mark: LogoMosaic; cell: string } | null;
  valuation: { words: string; round: EventView } | null;
  /** The latest number the company states, a run rate first. */
  revenue: StatementView | null;
  rounds: FundingList | null;
  backers: BackerGrid | null;
  investments: FundingList | null;
  /** Compute contracts, leases and acquisitions, newest first. None that a list above already shows. */
  deals: Deal[];
  /** In at least one event with a primary source. */
  indexable: boolean;
  reviewedAt: string;
}

function raised(org: OrgView, raises: readonly Raise[], ledger: LedgerModel): OrgProfile["raised"] {
  const { totals, rounds } = ledger.equityRaised(org.id);
  const [total] = totals;
  if (total?.value) {
    const how = rounds === 1 ? "in one closed equity round" : `in ${rounds} closed equity rounds`;
    return { text: totals.map(formatTotal).join(" + "), how, ...fundingMark(org, { value: total.value, currency: total.currency }) };
  }
  const ipo = raises.find(({ amount }) => amount.amount.measure === "ipo_proceeds");
  if (!ipo?.amount.amount.value) return null;
  const { value, currency } = ipo.amount.amount;
  return { text: ipo.amount.words, how: "in its IPO", ...fundingMark(org, { value, currency }) };
}

function deal(event: EventView, org: OrgView): Deal {
  const month = formatMonthYear(event.date);
  const { status } = event.event;
  const when = status === "closed" || status === "completed" ? month : `${EVENT_STATUS_LABELS[status].toLowerCase()} ${month}`;
  return {
    id: event.id,
    href: event.href,
    title: event.title,
    about: `${event.typeLabels[0]}, ${when}`,
    value: event.headline?.words ?? null,
    counterparty: fundingOrg(event.participants.find((p) => p.org !== org)?.org ?? org),
  };
}

export function getOrgProfile(org: OrgView, ledger: LedgerModel = defaultLedger): OrgProfile {
  const events = ledger.getEventsOf(org.id);
  const raises = raisesOf(org, events);
  const investments = investmentsOf(org, events);
  const listed = new Set([...raises, ...investments].map(({ amount }) => amount));
  const valued = events.find((e) => e.issuer === org && e.valuation && e.valuation.amount.status !== "reported");
  const statements = ledger.statementsOf(org.id);
  const revenue = (measure: StatementView["measure"]) => statements.find((s) => s.measure === measure && s.status !== "reported");
  return {
    org,
    raised: raised(org, raises, ledger),
    valuation: valued ? { words: valued.valuation!.words, round: valued } : null,
    revenue: revenue("revenue_run_rate") ?? revenue("revenue_reported") ?? null,
    rounds: fundingList(raises),
    backers: backerGrid(raises),
    investments: fundingList(investments),
    deals: events.filter((e) => e.route === "deals" && !(e.headline?.amount && listed.has(e.headline.amount))).map((e) => deal(e, org)),
    indexable: events.some((e) => e.primary),
    reviewedAt: [org.org.reviewedAt, ...events.flatMap((e) => [e.event.reviewedAt, ...e.event.corrections.map((c) => c.date)])].sort().at(-1)!,
  };
}
