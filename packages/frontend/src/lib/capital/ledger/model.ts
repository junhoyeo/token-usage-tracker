import { companyPath, dealOgImagePath, dealPath, investorPath, roundOgImagePath, roundPath } from "../urls";
import { valuationRatio, type ValuationRatio } from "./ratio";
import { hasPrimarySource, ledgerContent, type LedgerContent } from "./content";
import { formatAmountShort, formatAmountWords, formatQuantity, formatQuantityWords, formatTerm, monogram } from "./format";
import {
  AMOUNT_STATUS_LABELS,
  CATEGORY_LABELS,
  EVENT_STATUS_LABELS,
  EVENT_TYPE_LABELS,
  INVESTOR_TYPE_LABELS,
  feedTag,
} from "./labels";
import type {
  Amount,
  CapitalEvent,
  EventType,
  Fact,
  Measure,
  Org,
  Quantity,
  Role,
  Source,
  Statement,
} from "./schema";
import { totalsByCurrency, type LedgerTotal } from "./total";

/**
 * Derived views over the Capital v2 ledger. Pages import from "@/lib/capital/ledger".
 *
 * Definitions kept in one place so every page says the same thing:
 * - Equity raised: closed primary equity rounds Tokscale tracks (measure equity_raised, status
 *   closed), per currency. Excludes debt, secondary sales, Form D amounts and money already
 *   counted inside a later round (includedIn) or inside a larger amount (partOf).
 * - Compute deals: deals of a compute, lease, chip or power type. Contract values are stated
 *   totals over multi-year terms, never annual spend.
 * - Press-reported numbers ("reported") are shown with the outlet and never enter totals or
 *   header facts.
 */

const COMPUTE_TYPES: ReadonlySet<EventType> = new Set<EventType>([
  "compute_contract",
  "compute_commitment",
  "datacenter_lease",
  "chip_supply",
  "ppa",
  "joint_venture",
  "asset_sale",
]);

/* ------------------------------------------------------------------ views */

export interface OrgView {
  org: Org;
  id: string;
  slug: string;
  name: string;
  /** Short form for dense tables. */
  displayName: string;
  /** Has a page under /capital/companies, also when it invests. The others are under /capital/investors. */
  isCompany: boolean;
  href: string;
  monogram: string;
  logo: string | null;
  /** Full-bleed square picture, shown when there is no `logo`. */
  avatar: string | null;
  /** "Hyperscaler, AI lab", or for an investor "Venture capital". */
  typeText: string;
  /** "Public · NASDAQ: CRWV", "Private", "Part of SpaceX". */
  statusText: string;
}

export interface AmountView {
  amount: Amount;
  event: CapitalEvent | null;
  source: Source;
  short: string;
  words: string;
  statusLabel: string;
  term: string | null;
  skipped: "included_in" | "part_of" | "alternative" | null;
  from: OrgView | null;
  to: OrgView | null;
}

export interface QuantityView {
  quantity: Quantity;
  source: Source;
  short: string;
  words: string;
  term: string | null;
}

export interface ParticipantView {
  org: OrgView;
  roles: Role[];
}

export interface EventRef {
  id: string;
  slug: string;
  title: string;
  date: string;
  href: string;
}

export interface EventView extends EventRef {
  event: CapitalEvent;
  route: "rounds" | "deals";
  ogImage: string;
  tag: string;
  typeLabels: string[];
  statusLabel: string;
  issuer: OrgView | null;
  participants: ParticipantView[];
  amounts: AmountView[];
  quantities: QuantityView[];
  facts: Array<Fact & { source: Source }>;
  sources: Source[];
  primary: boolean;
  /** Indexable when at least one source is primary evidence. */
  indexable: boolean;
  /** The number a feed row shows: a money amount, else a quantity. */
  headline: { short: string; words: string; kind: "amount" | "quantity"; countedElsewhere: boolean; amount: AmountView | null; source: Source } | null;
  /** Second number for rounds: the post-money valuation. */
  valuation: AmountView | null;
  /** "Anthropic ↔ Akamai" for deals; the issuer for financing. */
  partiesText: string;
  relations: Array<{ type: string; note: string | null; event: EventRef }>;
  isCompute: boolean;
}

/* ---------------------------------------------------------------- helpers */

const byDateDesc = (a: { date: string; id: string }, b: { date: string; id: string }) =>
  b.date.localeCompare(a.date) || a.id.localeCompare(b.id);

function eventRoute(event: CapitalEvent): "rounds" | "deals" {
  return event.kind === "deal" || event.kind === "acquisition" ? "deals" : "rounds";
}

function eventHref(event: CapitalEvent): string {
  return eventRoute(event) === "rounds" ? roundPath(event.slug) : dealPath(event.slug);
}

const HEADLINE_MEASURES: Measure[] = [
  "equity_raised",
  "ipo_proceeds",
  "debt_raised",
  "contract_value",
  "compute_commitment",
  "purchase_price",
  "form_d_amount_sold",
  "equity_investment",
  "investment_commitment",
  "form_d_offering_amount",
];

export function createLedgerModel(content: LedgerContent) {
  const { orgs, sources, events, statements } = content;

  const orgViewCache = new Map<string, OrgView>();
  function orgView(id: string): OrgView {
    const cached = orgViewCache.get(id);
    if (cached) return cached;
    const org = orgs.get(id);
    if (!org) throw new Error(`unknown org ${id}`);
    const isCompany = org.kinds.includes("company");
    const ticker = org.ids.tickers[0] ? `${org.ids.tickers[0].exchange}: ${org.ids.tickers[0].symbol}` : null;
    const parent = org.parent ? orgs.get(org.parent.org) : undefined;
    const statusText =
      org.status === "public"
        ? ticker
          ? `Public · ${ticker}`
          : `Public${org.statusNote ? ` · ${org.statusNote}` : ""}`
        : org.status === "subsidiary" && parent
          ? `Part of ${parent.name}`
          : org.status === "acquired" && parent
            ? `Acquired by ${parent.name}`
            : org.status === "private"
              ? org.statusNote
                ? `Private · ${org.statusNote}`
                : "Private"
              : org.status.charAt(0).toUpperCase() + org.status.slice(1);
    const view: OrgView = {
      org,
      id: org.id,
      slug: org.slug,
      name: org.name,
      displayName: org.shortName ?? org.name,
      isCompany,
      href: isCompany ? companyPath(org.slug) : investorPath(org.slug),
      monogram: monogram(org.shortName ?? org.name),
      logo: org.logo ?? null,
      avatar: org.avatar ?? null,
      typeText: (isCompany ? org.categories.map((c) => CATEGORY_LABELS[c]) : org.investorTypes.map((t) => INVESTOR_TYPE_LABELS[t])).join(", "),
      statusText,
    };
    orgViewCache.set(id, view);
    return view;
  }

  const sourceOf = (id: string) => {
    const source = sources.get(id);
    if (!source) throw new Error(`unknown source ${id}`);
    return source;
  };

  function amountView(amount: Amount, event: CapitalEvent | null): AmountView {
    return {
      amount,
      event,
      source: sourceOf(amount.sourceId),
      short: formatAmountShort(amount),
      words: formatAmountWords(amount),
      statusLabel:
        amount.status === "reported" ? `Reported by ${sourceOf(amount.sourceId).publisher}` : AMOUNT_STATUS_LABELS[amount.status],
      term: formatTerm(amount.term),
      skipped: amount.includedIn ? "included_in" : amount.partOf ? "part_of" : amount.alternativeTo ? "alternative" : null,
      from: amount.from ? orgView(amount.from) : null,
      to: amount.to ? orgView(amount.to) : null,
    };
  }

  const refOf = (event: CapitalEvent): EventRef => ({
    id: event.id,
    slug: event.slug,
    title: event.title,
    date: event.date,
    href: eventHref(event),
  });

  const eventViewCache = new Map<string, EventView>();
  function eventView(event: CapitalEvent): EventView {
    const cached = eventViewCache.get(event.id);
    if (cached) return cached;
    const participants = event.participants.map((p) => ({ org: orgView(p.org), roles: p.roles }));
    const issuerEntry =
      participants.find((p) => p.roles.includes("issuer")) ??
      participants.find((p) => p.roles.includes("borrower") || p.roles.includes("filer")) ??
      participants.find((p) => p.roles.includes("target")) ??
      null;
    const amounts = event.amounts.map((a) => amountView(a, event));
    const quantities = event.quantities.map((q) => ({
      quantity: q,
      source: sourceOf(q.sourceId),
      short: formatQuantity(q),
      words: formatQuantityWords(q),
      term: formatTerm(q.term),
    }));
    const eventSources = event.sourceIds.map(sourceOf);
    const primary = hasPrimarySource(event.sourceIds, sources);

    const isCompute = event.types.some((t) => COMPUTE_TYPES.has(t));
    // A compute deal leads with its contract, not ancillary financing. Financing events still
    // lead with money raised, even when they also include a compute commitment.
    const headlineMeasures: Measure[] =
      event.kind === "deal" && isCompute
        ? ["contract_value", "compute_commitment", ...HEADLINE_MEASURES]
        : event.kind === "acquisition"
          ? ["purchase_price", ...HEADLINE_MEASURES]
          : HEADLINE_MEASURES;
    // A counted amount first; else an amount a later event already counts; else a quantity.
    const headlineAmount =
      headlineMeasures.map((m) => amounts.find((a) => a.amount.measure === m && a.skipped === null)).find(Boolean) ??
      headlineMeasures.map((m) => amounts.find((a) => a.amount.measure === m && a.skipped === "included_in")).find(Boolean) ??
      null;
    const headlineQuantity = quantities.find((q) => q.quantity.measure !== "shares" && q.quantity.measure !== "investors") ?? null;
    const headline = headlineAmount
      ? {
          short: headlineAmount.short,
          words: headlineAmount.words,
          kind: "amount" as const,
          countedElsewhere: headlineAmount.skipped === "included_in",
          amount: headlineAmount,
          source: headlineAmount.source,
        }
      : headlineQuantity
        ? { short: headlineQuantity.short, words: headlineQuantity.words, kind: "quantity" as const, countedElsewhere: false, amount: null, source: headlineQuantity.source }
        : null;

    const side = (roles: Role[]) => participants.filter((p) => p.roles.some((r) => roles.includes(r)));
    const buyers = side(["buyer", "lessee", "acquirer"]);
    const providers = side(["provider", "lessor", "target", "seller"]);
    const partiesText =
      eventRoute(event) === "deals" && buyers.length > 0 && providers.length > 0
        ? `${buyers.map((p) => p.org.displayName).join(", ")} ↔ ${providers.map((p) => p.org.displayName).join(", ")}`
        : (issuerEntry?.org.displayName ?? participants[0].org.displayName);

    const view: EventView = {
      ...refOf(event),
      event,
      route: eventRoute(event),
      ogImage: eventRoute(event) === "rounds" ? roundOgImagePath(event.slug) : dealOgImagePath(event.slug),
      tag: feedTag(event.kind === "deal" && isCompute ? event.types.filter((t) => COMPUTE_TYPES.has(t)) : event.types),
      typeLabels: event.types.map((t) => EVENT_TYPE_LABELS[t]),
      statusLabel: EVENT_STATUS_LABELS[event.status],
      issuer: issuerEntry?.org ?? null,
      participants,
      amounts,
      quantities,
      facts: event.facts.map((f) => ({ ...f, source: sourceOf(f.sourceId) })),
      sources: eventSources,
      primary,
      indexable: primary,
      headline,
      valuation: amounts.find((a) => a.amount.measure === "valuation_post") ?? null,
      partiesText,
      relations: event.relations.map((r) => ({ type: r.type, note: r.note ?? null, event: refOf(events.get(r.event)!) })),
      isCompute,
    };
    eventViewCache.set(event.id, view);
    return view;
  }

  const allEvents = () => [...events.values()].map(eventView).sort(byDateDesc);
  const eventsOf = (orgId: string) => allEvents().filter((e) => e.event.participants.some((p) => p.org === orgId));

  /** Closed primary equity rounds where the org raised money, per currency. */
  function equityRaised(orgId: string): { totals: LedgerTotal[]; rounds: number } {
    const amounts = [...events.values()]
      .filter((e) => e.kind === "financing" && e.types.includes("equity_round"))
      .flatMap((e) => e.amounts)
      .filter((a) => a.measure === "equity_raised" && a.to === orgId && a.status === "closed");
    const totals = totalsByCurrency(amounts, "equity_raised").filter((t) => t.value !== null);
    return { totals, rounds: totals.reduce((n, t) => n + t.counted.length, 0) };
  }

  function statementsOf(orgId: string): Array<Statement & { source: Source; words: string }> {
    return statements
      .filter((s) => s.org === orgId)
      .sort((a, b) => b.asOf.localeCompare(a.asOf) || a.id.localeCompare(b.id))
      .map((s) => ({
        ...s,
        source: sourceOf(s.sourceId),
        words: formatAmountWords(s),
      }));
  }

  /** Previous equity round of the same issuer that states a post-money valuation. */
  function previousRound(e: EventView): EventView | null {
    if (!e.issuer || !e.event.types.includes("equity_round")) return null;
    return (
      allEvents()
        .filter(
          (r) =>
            r.id !== e.id &&
            r.route === "rounds" &&
            r.issuer?.id === e.issuer?.id &&
            r.event.types.includes("equity_round") &&
            r.date < e.date &&
            r.valuation !== null &&
            r.valuation.amount.status !== "reported"
        )
        .sort((a, b) => b.date.localeCompare(a.date))[0] ?? null
    );
  }

  /**
   * Step-up in post-money valuation vs the previous round, computed by Tokscale. Only between
   * two sourced, non-press valuations in the same currency. Bounds/approximations survive;
   * incompatible bounds return null rather than pretending their thresholds are exact values.
   */
  function stepUp(e: EventView): (ValuationRatio & { previous: EventView; formula: string }) | null {
    const previous = previousRound(e);
    const now = e.valuation?.amount;
    const before = previous?.valuation?.amount;
    if (!previous || !now || !before || now.status === "reported") return null;
    const result = valuationRatio(now, before);
    return result ? { ...result, previous, formula: `${formatAmountShort(now)} ÷ ${formatAmountShort(before)}` } : null;
  }

  const reviewedAt = () =>
    [
      ...[...events.values()].map((e) => e.reviewedAt),
      ...[...events.values()].flatMap((e) => e.corrections.map((c) => c.date)),
      ...[...orgs.values()].map((o) => o.reviewedAt),
    ]
      .sort()
      .at(-1)!;

  return {
    content,
    eventView,
    /** Newest first. */
    getEvents: allEvents,
    getEventsOf: eventsOf,
    getEvent: (slug: string) => {
      const event = [...events.values()].find((e) => e.slug === slug);
      return event ? eventView(event) : null;
    },
    /** Organizations in at least one event. Each has a page; there is nothing to show for the others. */
    getOrgs: () => [...orgs.keys()].filter((id) => eventsOf(id).length > 0).map(orgView),
    stepUp,
    equityRaised,
    statementsOf,
    reviewedAt,
    sourceOf,
  };
}

export type LedgerModel = ReturnType<typeof createLedgerModel>;
export type StatementView = ReturnType<LedgerModel["statementsOf"]>[number];

export const ledger: LedgerModel = createLedgerModel(ledgerContent);
