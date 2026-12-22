import type { Metadata } from "next";
import Link from "next/link";
import { notFound } from "next/navigation";
import { BackerGrid } from "@/components/capital/BackerGrid";
import { RoundList } from "@/components/capital/RoundList";
import { MarkRow } from "@/components/mosaic/MarkRow";
import { capitalUrl, methodologyPath } from "@/lib/capital";
import { formatPartialDate, ledger } from "@/lib/capital/ledger";
import { getCapitalOverview } from "@/lib/capital/ledger/funding";
import { TOKSCALE_X_HANDLE } from "@/lib/community";
import { CapitalShell } from "./_components/CapitalShell";
import { JsonLd } from "./_components/JsonLd";
import styles from "./page.module.css";

const TITLE = "AI Lab Funding: Rounds, Valuations and Investors | Tokscale";
const DESCRIPTION =
  "Every funding round of OpenAI, Anthropic, xAI and Mistral that Tokscale tracks: the amount, the valuation and who invested, each with its source.";

export const metadata: Metadata = {
  title: TITLE,
  description: DESCRIPTION,
  alternates: { canonical: capitalUrl() },
  openGraph: { title: TITLE, description: DESCRIPTION, type: "website", url: capitalUrl(), siteName: "Tokscale" },
  twitter: { card: "summary_large_image", site: TOKSCALE_X_HANDLE, title: TITLE, description: DESCRIPTION },
};

export default function CapitalPage() {
  const overview = getCapitalOverview();
  if (!overview) notFound();
  const { year, total, otherTotals, labs, cell, funding, backers } = overview;
  const reviewed = ledger.reviewedAt();

  return (
    <CapitalShell>
      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@type": "CollectionPage",
          name: "AI lab funding",
          description: DESCRIPTION,
          url: capitalUrl(),
          dateModified: reviewed,
        }}
      />
      <header className={styles.head}>
        <h1>
          AI labs raised {total} in {year}.
        </h1>
        <p>Closed equity rounds. Each square is {cell}.</p>
      </header>
      <MarkRow
        items={labs.map(({ org, href, raised, note, mark }) => ({
          key: org.id,
          href,
          mark,
          name: org.name,
          lines: [`${raised} raised`, note ?? ""],
        }))}
      />

      <section aria-labelledby="rounds">
        <header className={styles.head}>
          <h2 id="rounds">Every round, newest first.</h2>
          <p>Each square is {funding.cell}.</p>
        </header>
        <RoundList rows={funding.rows} />
      </section>

      {backers ? (
        <section aria-labelledby="investors">
          <header className={styles.head}>
            <h2 id="investors">Who backs whom.</h2>
            <p>Investors in two or more rounds. A bright square led the round, a dim one joined it.</p>
          </header>
          <div className={styles.backers}>
            <BackerGrid grid={backers} />
          </div>
        </section>
      ) : null}

      <p className={styles.note}>
        Every number comes from a filing or a company announcement. Valuations are post‑money. The {year} total counts closed
        equity rounds, not IPOs or signed deals
        {otherTotals.length > 0 ? `, and leaves out ${otherTotals.join(" and ")}, because currencies are never converted` : ""}.
        Reviewed {formatPartialDate(reviewed)}. <Link href={methodologyPath()}>How we count</Link>
      </p>
    </CapitalShell>
  );
}
