/**
 * Data for the Capital section on the home page: the equity rounds AI labs closed in the latest
 * year, who put money in, and at what valuation. Compute deals and capital spending are on /capital.
 *
 * The total comes from the same function as the /capital overview. It counts one currency:
 * currencies are never converted or added together.
 */
import { markBar, type LogoMosaic } from "@/lib/mosaic/marks";
import { formatMonthYear, formatTotal } from "./format";
import { ledger as defaultLedger, type EventView, type LedgerModel, type OrgView } from "./model";
import type { Role } from "./schema";

export interface HomeOrg extends Pick<OrgView, "id" | "logo" | "avatar" | "monogram"> {
  name: string;
}

export interface HomeRound {
  id: string;
  lab: HomeOrg;
  /** "Series H, May 2026", or only the month for a round without a name. */
  label: string;
  amount: string;
  /** One cell per `billionsPerCell`, in the round's currency. */
  bar: LogoMosaic;
  /** Post-money. Null when the company did not state it; a press report does not count. */
  valuation: string | null;
  /** The first few, leads first. */
  investors: HomeOrg[];
  investorCount: number;
  href: string;
}

export interface HomeCapital {
  year: string;
  total: string;
  /** Totals in other currencies, which `total` leaves out. */
  otherTotals: string[];
  /** 1, until the biggest round would not fit the bar. */
  billionsPerCell: number;
  /** Newest first. */
  rounds: HomeRound[];
}

const ROUND_LIMIT = 6;
const INVESTOR_LIMIT = 4;
const BAR_ROWS = 3;
/** The room CapitalPreview leaves for a bar. */
const BAR_COLUMNS = 41;
const BILLION = 1e9;
const LEADS: readonly Role[] = ["lead_investor", "co_lead"];
const OTHERS: readonly Role[] = ["investor", "strategic_investor"];

const homeOrg = ({ id, displayName, logo, avatar, monogram }: OrgView): HomeOrg => ({ id, name: displayName, logo, avatar, monogram });

function investors(round: EventView): OrgView[] {
  const having = (roles: readonly Role[]) => round.participants.filter((p) => p.roles.some((role) => roles.includes(role)));
  return [...new Set([...having(LEADS), ...having(OTHERS)].map((p) => p.org))];
}

export function getHomeCapital(ledger: LedgerModel = defaultLedger): HomeCapital | null {
  const closed = ledger.getRounds().flatMap((round) => {
    const lab = round.issuer;
    const raised = round.amounts.find(
      ({ amount, skipped }) => amount.measure === "equity_raised" && amount.status === "closed" && skipped === null,
    );
    return lab?.org.categories.includes("ai-lab") && round.event.types.includes("equity_round") && raised?.amount.value
      ? [{ round, lab, amount: raised.short, value: raised.amount.value }]
      : [];
  });
  const year = closed[0]?.round.date.slice(0, 4);
  if (!year) return null;

  const latest = closed.filter(({ round }) => round.date.startsWith(year)).slice(0, ROUND_LIMIT);
  const biggest = Math.max(...latest.map(({ value }) => value));
  const billionsPerCell = Math.ceil(biggest / BILLION / (BAR_ROWS * BAR_COLUMNS));
  const [total, ...others] = ledger.equityYtd(year);
  return {
    year,
    total: formatTotal(total),
    otherTotals: others.map(formatTotal),
    billionsPerCell,
    rounds: latest.map(({ round, lab, amount, value }) => {
      const backers = investors(round);
      const cells = Math.max(1, Math.round(value / BILLION / billionsPerCell));
      return {
        id: round.id,
        lab: homeOrg(lab),
        label: [round.event.roundLabel, formatMonthYear(round.date)].filter(Boolean).join(", "),
        amount,
        bar: markBar(lab.logo ?? lab.avatar, cells, BAR_ROWS),
        valuation: round.valuation && round.valuation.amount.status !== "reported" ? round.valuation.short : null,
        investors: backers.slice(0, INVESTOR_LIMIT).map(homeOrg),
        investorCount: backers.length,
        href: round.href,
      };
    }),
  };
}
