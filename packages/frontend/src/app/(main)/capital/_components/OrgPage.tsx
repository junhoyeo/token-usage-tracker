import type { Metadata } from "next";
import Link from "next/link";
import { BackerGrid } from "@/components/capital/BackerGrid";
import { OrgTile } from "@/components/capital/OrgTile";
import { RoundList } from "@/components/capital/RoundList";
import { absoluteUrl, capitalUrl, edgarFilingsUrl, methodologyPath } from "@/lib/capital";
import { formatMonthYear, formatPartialDate, ledger, type OrgView } from "@/lib/capital/ledger";
import { getOrgProfile, type OrgProfile } from "@/lib/capital/ledger/profile";
import { TOKSCALE_X_HANDLE } from "@/lib/community";
import { CapitalShell } from "./CapitalShell";
import { DetailHead, SourceLink, Stats, type Stat } from "./detail";
import styles from "./detail.module.css";
import { JsonLd } from "./JsonLd";

const COUNTRY = new Intl.DisplayNames("en", { type: "region" });

export const orgBySlug = (slug: string, isCompany: boolean) =>
  ledger.getOrgs().find((org) => org.slug === slug && org.isCompany === isCompany) ?? null;

export const orgParams = (isCompany: boolean) =>
  ledger.getOrgs().filter((org) => org.isCompany === isCompany).map(({ slug }) => ({ slug }));

export function orgMetadata(org: OrgView | null): Metadata {
  if (!org) return { title: "Not found | Tokscale", robots: { index: false } };
  const { raised, valuation, indexable } = getOrgProfile(org);
  const title = `${org.name}: ${raised ? "Funding Rounds, Valuation and Investors" : "AI Investments and Deals"} | Tokscale`;
  const money = [raised ? `raised ${raised.text} ${raised.how}` : null, valuation ? `was valued at ${valuation.words}` : null].filter(Boolean);
  const description = [org.org.description, money.length > 0 ? `It ${money.join(" and ")}.` : null].filter(Boolean).join(" ");
  const canonical = absoluteUrl(org.href);
  return {
    title,
    description,
    alternates: { canonical },
    robots: indexable ? undefined : { index: false, follow: true },
    openGraph: { title, description, type: "profile", url: canonical, siteName: "Tokscale" },
    twitter: { card: "summary", site: TOKSCALE_X_HANDLE, title, description },
  };
}

function stats({ raised, valuation, revenue }: OrgProfile): Stat[] {
  return [
    raised ? { label: "Raised", value: raised.text, note: raised.how } : null,
    valuation
      ? {
          label: "Valuation",
          value: valuation.words,
          note: (
            <Link href={valuation.round.href}>
              {[valuation.round.event.roundLabel, formatMonthYear(valuation.round.date)].filter(Boolean).join(", ")}
            </Link>
          ),
        }
      : null,
    revenue
      ? {
          label: revenue.measure === "revenue_run_rate" ? "Run-rate revenue" : revenue.label.split(",")[0],
          value: revenue.words,
          note: (
            <>
              {revenue.period?.label ?? formatMonthYear(revenue.asOf)}, <SourceLink source={revenue.source} />
            </>
          ),
        }
      : null,
  ].filter((stat) => stat !== null);
}

function About({ org }: { org: OrgView }) {
  const { hq, founded, website, ids, labSlugs } = org.org;
  return (
    <ul className={styles.about}>
      <li>{org.typeText}</li>
      {org.isCompany ? <li>{org.statusText}</li> : null}
      {hq ? <li>{[hq.city, COUNTRY.of(hq.country)].filter(Boolean).join(", ")}</li> : null}
      {founded ? <li>Founded {founded.date.slice(0, 4)}</li> : null}
      {website ? (
        <li>
          <a href={website} target="_blank" rel="noopener noreferrer">
            {new URL(website).hostname.replace(/^www\./, "")} <span aria-hidden="true">↗</span>
          </a>
        </li>
      ) : null}
      {ids.secCik[0] ? (
        <li>
          <a href={edgarFilingsUrl(ids.secCik[0])} target="_blank" rel="noopener noreferrer">
            SEC filings <span aria-hidden="true">↗</span>
          </a>
        </li>
      ) : null}
      {labSlugs[0] ? (
        <li>
          <Link href={`/models/all?lab=${labSlugs[0]}`}>Its models on Tokscale</Link>
        </li>
      ) : null}
    </ul>
  );
}

/** A company or an investor: what it raised and from whom, and what it put into others. */
export function OrgPage({ org }: { org: OrgView }) {
  const profile = getOrgProfile(org);
  const { raised, rounds, backers, investments, deals, reviewedAt } = profile;
  return (
    <CapitalShell>
      <JsonLd data={orgJsonLd(org)} />
      <DetailHead money={raised}>
        {raised ? null : (
          <div className={styles.org}>
            <OrgTile org={org} size={56} />
          </div>
        )}
        <h1>{org.name}</h1>
        <p className={styles.summary}>{org.org.description}</p>
        <About org={org} />
        <Stats items={stats(profile)} />
      </DetailHead>

      {rounds ? (
        <section className={styles.section} aria-labelledby="rounds">
          <h2 id="rounds">Money raised</h2>
          <p>Each square is {rounds.cell}.</p>
          <RoundList rows={rounds.rows} company={false} />
        </section>
      ) : null}

      {backers ? (
        <section className={styles.section} aria-labelledby="investors">
          <h2 id="investors">Investors</h2>
          <p>A bright square led the round, a dim one joined it.</p>
          <BackerGrid grid={backers} />
        </section>
      ) : null}

      {investments ? (
        <section className={styles.section} aria-labelledby="investments">
          <h2 id="investments">Investments</h2>
          <p>Amounts are the whole round, not its share. Each square is {investments.cell}.</p>
          <RoundList rows={investments.rows} />
        </section>
      ) : null}

      {deals.length > 0 ? (
        <section className={styles.section} aria-labelledby="deals">
          <h2 id="deals">Deals</h2>
          <p>Contract values are totals over the whole term.</p>
          <ul className={styles.deals}>
            {deals.map(({ id, href, title, about, value, counterparty }) => (
              <li key={id} data-row-link="">
                <OrgTile org={counterparty} size={40} />
                <span>
                  <Link href={href} data-row-primary="">
                    {title}
                  </Link>
                  <small>{about}</small>
                </span>
                {value ? <b>{value}</b> : null}
              </li>
            ))}
          </ul>
        </section>
      ) : null}

      <p className={styles.foot}>
        Every number comes from a filing or a company announcement; open a round or a deal to see the quote. Reviewed{" "}
        {formatPartialDate(reviewedAt)}. <Link href={methodologyPath()}>How we count</Link>,{" "}
        <Link href="/contact">report an error</Link>.
      </p>
    </CapitalShell>
  );
}

function orgJsonLd({ org, href }: OrgView) {
  const url = absoluteUrl(href);
  const { wikidata, tickers, secCik, secAdviser } = org.ids;
  const sameAs = [org.website, wikidata ? `https://www.wikidata.org/wiki/${wikidata}` : null].filter(Boolean);
  const identifier = secCik[0]
    ? { propertyID: "SEC CIK", value: String(Number(secCik[0])) }
    : secAdviser
      ? { propertyID: "SEC adviser number", value: secAdviser }
      : null;
  return {
    "@context": "https://schema.org",
    "@graph": [
      {
        "@type": org.status === "public" ? "Corporation" : "Organization",
        name: org.name,
        ...(org.legalNames[0] ? { legalName: org.legalNames[0] } : {}),
        ...(org.website ? { url: org.website } : {}),
        ...(org.founded ? { foundingDate: org.founded.date } : {}),
        ...(sameAs.length > 0 ? { sameAs } : {}),
        ...(tickers[0] ? { tickerSymbol: `${tickers[0].exchange}: ${tickers[0].symbol}` } : {}),
        ...(identifier ? { identifier: { "@type": "PropertyValue", ...identifier } } : {}),
        description: org.description,
        mainEntityOfPage: url,
      },
      {
        "@type": "BreadcrumbList",
        itemListElement: [
          { "@type": "ListItem", position: 1, name: "Capital", item: capitalUrl() },
          { "@type": "ListItem", position: 2, name: org.name, item: url },
        ],
      },
    ],
  };
}
