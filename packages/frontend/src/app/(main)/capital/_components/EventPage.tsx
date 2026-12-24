import type { Metadata } from "next";
import Link from "next/link";
import { OrgTile } from "@/components/capital/OrgTile";
import { absoluteUrl, capitalUrl, methodologyPath } from "@/lib/capital";
import {
  MEASURE_LABELS,
  QUANTITY_UNITS,
  ROLE_LABELS,
  formatMonthYear,
  formatPartialDate,
  ledger,
  sortForDisplay,
  type AmountView,
  type EventView,
  type OrgView,
  type QuantityView,
  type Role,
  type Source,
} from "@/lib/capital/ledger";
import { fundingMark } from "@/lib/capital/ledger/funding";
import { TOKSCALE_X_HANDLE } from "@/lib/community";
import { CapitalShell } from "./CapitalShell";
import { DetailHead, SourceLink, Stats, type Stat } from "./detail";
import styles from "./detail.module.css";
import { JsonLd } from "./JsonLd";

export const eventBySlug = (slug: string, route: EventView["route"]) => {
  const event = ledger.getEvent(slug);
  return event?.route === route ? event : null;
};

export const eventParams = (route: EventView["route"]) =>
  ledger.getEvents().filter((event) => event.route === route).map(({ slug }) => ({ slug }));

/** "Anthropic Series H: $65B at $965B Post-Money (May 2026)" when sourced; the plain title otherwise. */
export function eventSeoTitle(e: EventView): string {
  const headline = e.primary && e.headline?.kind === "amount" ? e.headline.short : null;
  const valuation = e.primary && e.valuation && e.valuation.amount.status !== "reported" ? e.valuation.short : null;
  const money = headline ? `: ${headline}${valuation ? ` at ${valuation} Post-Money` : ""}` : "";
  return `${e.title}${money} (${formatMonthYear(e.date)})`;
}

export function eventMetadata(e: EventView | null): Metadata {
  if (!e) return { title: "Not found | Tokscale", robots: { index: false } };
  const title = `${eventSeoTitle(e)} | Tokscale`;
  const description = e.event.summary;
  const canonical = absoluteUrl(e.href);
  const image = { url: absoluteUrl(e.ogImage), width: 1200, height: 630, alt: e.title };
  return {
    title,
    description,
    alternates: { canonical },
    // Events without a primary source stay out of search results.
    robots: e.indexable ? undefined : { index: false, follow: true },
    openGraph: { title, description, type: "article", url: canonical, siteName: "Tokscale", images: [image], publishedTime: e.date, modifiedTime: e.event.reviewedAt },
    twitter: { card: "summary_large_image", site: TOKSCALE_X_HANDLE, title, description, images: [image.url] },
  };
}

const amountLabel = ({ amount }: AmountView) => amount.label ?? MEASURE_LABELS[amount.measure];
const quantityLabel = ({ quantity }: QuantityView) => quantity.label ?? QUANTITY_UNITS[quantity.measure].label;
/** The outlet of a number that only the press has. */
const reportedBy = ({ amount, statusLabel }: AmountView) => (amount.status === "reported" ? statusLabel : null);

/** The headline first, then the other counted amounts, the capacity and the step-up in valuation. */
function stats(e: EventView): Stat[] {
  const counted = sortForDisplay(
    e.amounts.filter(({ skipped, amount }) => skipped === null && amount.measure !== "price_per_share"),
    ({ amount }) => amount.measure,
  );
  const headline = e.headline?.amount;
  const amounts = (headline && counted.includes(headline) ? [headline, ...counted.filter((a) => a !== headline)] : counted).slice(0, 3);
  const capacity = e.quantities.find(({ quantity }) => quantity.measure !== "shares" && quantity.measure !== "investors") ?? e.quantities[0];
  const step = ledger.stepUp(e);
  return [
    ...amounts.map((a) => ({ label: amountLabel(a), value: a.words, note: [reportedBy(a), a.term].filter(Boolean).join(", ") })),
    ...(capacity && amounts.length < 3 ? [{ label: quantityLabel(capacity), value: capacity.words, note: capacity.term }] : []),
    ...(step ? [{ label: `Step-up vs ${step.previous.event.roundLabel ?? "the previous round"}`, value: step.short, note: step.formula }] : []),
  ];
}

const PARTY_ORDER: readonly Role[] = [
  "buyer", "lessee", "acquirer", "provider", "lessor", "target", "seller", "lead_investor", "co_lead", "investor",
  "strategic_investor", "lender", "partner", "borrower", "filer", "issuer",
];
const INVESTOR_LABELS: Partial<Record<Role, string>> = {
  lead_investor: "Led by",
  co_lead: "Co-led by",
  investor: "Joined by",
  strategic_investor: "Joined by",
  lender: "Lent by",
};

/** Everyone in the event under their main role. A round leaves out who raised it, which is above. */
function parties(e: EventView) {
  const groups = new Map<string, OrgView[]>();
  const others = e.participants.filter(({ org }) => e.route === "deals" || org !== e.issuer);
  for (const role of PARTY_ORDER) {
    for (const { org, roles } of others) {
      if (PARTY_ORDER.find((r) => roles.includes(r)) !== role) continue;
      const label = INVESTOR_LABELS[role] ?? ROLE_LABELS[role];
      groups.set(label, [...(groups.get(label) ?? []), org]);
    }
  }
  return [...groups];
}

/** Why an amount is not added to totals. */
const SKIPPED = { included_in: "Counted in a later round", part_of: "Part of a bigger amount", alternative: "Another figure for the same thing" };

interface Evidence {
  quote: string;
  source: Source;
  numbers: Array<{ key: string; label: string; value: string; note: string }>;
}

/** Each quoted sentence with the numbers it supports. */
function evidence(e: EventView): Evidence[] {
  const byQuote = new Map<string, Evidence>();
  const add = ({ quote, sourceId }: { quote: string; sourceId: string }, source: Source, number: Evidence["numbers"][number]) => {
    const key = `${sourceId} ${quote}`;
    const entry = byQuote.get(key) ?? { quote, source, numbers: [] };
    entry.numbers.push(number);
    byQuote.set(key, entry);
  };
  for (const a of e.amounts) {
    const note = [reportedBy(a), a.term, a.skipped ? SKIPPED[a.skipped] : null, a.amount.condition].filter(Boolean).join(". ");
    add(a.amount, a.source, { key: a.amount.id, label: amountLabel(a), value: a.words, note });
  }
  for (const q of e.quantities) {
    const note = [q.term, q.quantity.condition].filter(Boolean).join(". ");
    add(q.quantity, q.source, { key: q.quantity.id, label: quantityLabel(q), value: q.words, note });
  }
  return [...byQuote.values()];
}

/** One round or deal: how much, from whom, and the sentence each number comes from. */
export function EventPage({ e }: { e: EventView }) {
  const { headline, issuer } = e;
  const raised = e.route === "rounds" && issuer && headline?.amount?.amount.value ? headline.amount.amount : null;
  const who = parties(e);
  const quotes = evidence(e);
  const step = ledger.stepUp(e);
  const related = [
    ...(step ? [{ event: step.previous, note: "The previous round." }] : []),
    ...e.relations.filter(({ event }) => event.id !== step?.previous.id),
  ];
  return (
    <CapitalShell>
      <JsonLd data={eventJsonLd(e)} />
      <DetailHead money={raised ? fundingMark(issuer!, { value: raised.value!, currency: raised.currency }) : null}>
        {e.route === "rounds" && issuer ? (
          <Link className={styles.org} href={issuer.href}>
            <OrgTile org={issuer} size={40} />
            {issuer.name}
          </Link>
        ) : null}
        <h1>{e.title}</h1>
        <p className={styles.summary}>{e.event.summary}</p>
        <ul className={styles.about}>
          <li>{e.typeLabels.join(", ")}</li>
          <li>
            {e.statusLabel} {formatPartialDate(e.date)}
          </li>
        </ul>
        <Stats items={stats(e)} />
      </DetailHead>

      {who.length > 0 ? (
        <dl className={styles.parties}>
          {who.map(([label, orgs]) => (
            <div key={label} style={{ display: "contents" }}>
              <dt>{label}</dt>
              <dd>
                {orgs.map((org) => (
                  <Link key={org.id} href={org.href}>
                    <OrgTile org={org} size={28} />
                    {org.name}
                  </Link>
                ))}
              </dd>
            </div>
          ))}
        </dl>
      ) : null}

      {e.facts.length > 0 ? (
        <section className={styles.section} aria-labelledby="details">
          <h2 id="details">Details</h2>
          <dl className={styles.facts}>
            {e.facts.map(({ label, text, source }) => (
              <div key={label}>
                <dt>{label}</dt>
                <dd>
                  {text} <SourceLink source={source} />
                </dd>
              </div>
            ))}
          </dl>
        </section>
      ) : null}

      {quotes.length > 0 ? (
        <section className={styles.section} aria-labelledby="numbers">
          <h2 id="numbers">Where the numbers come from</h2>
          {e.primary ? null : <p>Only the press reports this, so it never enters a total.</p>}
          <ul className={styles.evidence}>
            {quotes.map(({ quote, source, numbers }) => (
              <li key={numbers[0].key}>
                <dl>
                  {numbers.map(({ key, label, value, note }) => (
                    <div key={key}>
                      <dt>
                        {label}
                        {note ? <small>{note}</small> : null}
                      </dt>
                      <dd>{value}</dd>
                    </div>
                  ))}
                </dl>
                <div>
                  <blockquote>“{quote}”</blockquote>
                  <SourceLink source={source} />
                </div>
              </li>
            ))}
          </ul>
        </section>
      ) : null}

      {related.length > 0 ? (
        <section className={styles.section} aria-labelledby="related">
          <h2 id="related">Related</h2>
          <ul className={styles.related}>
            {related.map(({ event, note }) => (
              <li key={event.id} data-row-link="">
                <Link href={event.href} data-row-primary="">
                  {event.title}
                </Link>
                , {formatMonthYear(event.date)}. {note}
              </li>
            ))}
          </ul>
        </section>
      ) : null}

      <p className={styles.foot}>
        Sources:{" "}
        {e.sources.map((s, i) => (
          <span key={s.id}>
            {i > 0 ? "; " : null}
            {s.publisher},{" "}
            <a href={s.url} target="_blank" rel="noopener noreferrer">
              {s.title}
            </a>
            {s.publishedAt ? `, ${formatPartialDate(s.publishedAt)}` : null}
          </span>
        ))}
        . {e.event.corrections.map(({ date, text }) => `Corrected ${formatPartialDate(date)}: ${text} `)}
        Reviewed {formatPartialDate(e.event.reviewedAt)}. <Link href={methodologyPath()}>How we count</Link>,{" "}
        <Link href="/contact">report an error</Link>.
      </p>
    </CapitalShell>
  );
}

/** A WebPage about the issuer that mentions the participants. No fake "funding round" type. */
function eventJsonLd(e: EventView) {
  const url = absoluteUrl(e.href);
  const organization = ({ name, href }: OrgView) => ({ "@type": "Organization", name, url: absoluteUrl(href) });
  return {
    "@context": "https://schema.org",
    "@graph": [
      {
        "@type": "WebPage",
        name: e.title,
        description: e.event.summary,
        url,
        datePublished: e.date,
        dateModified: [e.event.reviewedAt, ...e.event.corrections.map((c) => c.date)].sort().at(-1),
        ...(e.issuer ? { about: organization(e.issuer) } : {}),
        mentions: e.participants.filter(({ org }) => org !== e.issuer).map(({ org }) => organization(org)),
        isBasedOn: e.sources.map((s) => s.url),
        image: absoluteUrl(e.ogImage),
      },
      {
        "@type": "BreadcrumbList",
        itemListElement: [
          { "@type": "ListItem", position: 1, name: "Capital", item: capitalUrl() },
          { "@type": "ListItem", position: 2, name: e.title, item: url },
        ],
      },
    ],
  };
}
