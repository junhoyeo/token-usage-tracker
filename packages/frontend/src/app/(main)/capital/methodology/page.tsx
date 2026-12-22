import type { Metadata } from "next";
import Link from "next/link";
import { methodologyUrl, roundPath } from "@/lib/capital";
import { formatPartialDate, ledger } from "@/lib/capital/ledger";
import { TOKSCALE_X_HANDLE } from "@/lib/community";
import { CapitalShell } from "../_components/CapitalShell";
import { DetailHead } from "../_components/detail";
import { JsonLd } from "../_components/JsonLd";
import styles from "./page.module.css";

const TITLE = "How Tokscale Counts AI Funding: Rounds, Valuations and Sources | Tokscale";
const DESCRIPTION =
  "The rules behind Tokscale's Capital pages: closed equity rounds only, money counted once, currencies never converted, and a quoted primary source for every number.";

export const metadata: Metadata = {
  title: TITLE,
  description: DESCRIPTION,
  alternates: { canonical: methodologyUrl() },
  openGraph: { title: TITLE, description: DESCRIPTION, type: "article", url: methodologyUrl(), siteName: "Tokscale" },
  twitter: { card: "summary", site: TOKSCALE_X_HANDLE, title: TITLE, description: DESCRIPTION },
};

export default function MethodologyPage() {
  const reviewed = ledger.reviewedAt();
  return (
    <CapitalShell>
      <JsonLd
        data={{
          "@context": "https://schema.org",
          "@type": "Article",
          headline: "How Tokscale counts AI funding",
          url: methodologyUrl(),
          dateModified: reviewed,
          author: { "@type": "Organization", name: "Tokscale" },
          publisher: { "@type": "Organization", name: "Tokscale" },
        }}
      />
      <DetailHead money={null}>
        <h1>How we count</h1>
      </DetailHead>
      <div className={styles.prose}>
        <h2>Money raised</h2>
        <p>
          The amount a lab raised is the sum of its closed equity rounds. It leaves out IPOs, debt, secondary sales, signed
          deals that have not closed, and amounts from a Form D. Other trackers add some of these, so their totals differ. The
          list of rounds shows IPOs and signed deals too, each with its own label.
        </p>
        <h2>Counted once</h2>
        <p>
          Companies often announce an investment and later fold it into a round. Amazon put $5 billion into Anthropic in April
          2026, and Anthropic’s <Link href={roundPath("anthropic-series-h-2026")}>Series H</Link> includes it. Totals count it
          once, in the round.
        </p>
        <h2>Currencies</h2>
        <p>Money stays in the currency it was raised in. Tokscale never converts currencies or adds them together.</p>
        <h2>Valuations</h2>
        <p>
          Valuations are post-money, as the company states them. A step-up is Tokscale’s own division of two such valuations in
          the same currency.
        </p>
        <h2>Investors</h2>
        <p>
          An investor is listed when a primary source names it in the round. What one investor put in appears only when a source
          says so.
        </p>
        <h2>Deals</h2>
        <p>Contract values are stated totals over a term of several years. They are not annual spending, and they are never added up.</p>
        <h2>Signs</h2>
        <p>
          ≈ is “about”, ≤ is “up to”, &gt; is “more than” and ≥ is “at least”, as the source words it. A dash means the source
          does not say, never zero.
        </p>
        <h2>Sources</h2>
        <p>
          Every number links to a document and carries the sentence it was copied from: a company announcement, an SEC filing or
          an exchange filing. Paid databases are not used. A number that only the press reports is labeled with the outlet and
          never enters a total. Talks and rumors are not listed.
        </p>
        <h2>Coverage and corrections</h2>
        <p>
          Tokscale follows a reviewed list of AI labs and the companies and investors around them, last reviewed{" "}
          {formatPartialDate(reviewed)}. Corrections appear on the page they change. <Link href="/contact">Tell us</Link> if you
          find an error. Nothing here is investment advice.
        </p>
      </div>
    </CapitalShell>
  );
}
