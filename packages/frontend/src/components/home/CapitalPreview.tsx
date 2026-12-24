"use client";

import Link from "next/link";
import styled from "styled-components";
import { RoundList } from "@/components/capital/RoundList";
import type { HomeCapital } from "@/lib/capital/ledger/funding";
import { Arrow, CenteredHead, Container, focusRing, Lead, Section, SectionTitle, TextLink } from "./primitives";

export function CapitalPreview({ data }: { data: HomeCapital | null }) {
  if (!data) return null;
  return (
    <Section aria-labelledby="home-capital-title">
      <Container>
        <CenteredHead>
          <SectionTitle id="home-capital-title">
            AI labs raised {data.total} in {data.year}.
          </SectionTitle>
          <Lead>Closed equity rounds, newest first. Each square is {data.funding.cell}.</Lead>
          <TextLink href="/capital">
            All rounds and investors <Arrow />
          </TextLink>
        </CenteredHead>
        <RoundList rows={data.funding.rows} />
        <Note>
          Every number comes from a filing or a company announcement. Valuations are post‑money.
          {data.otherTotals.length > 0
            ? ` The total leaves out ${data.otherTotals.join(" and ")}, because currencies are never converted.`
            : null}{" "}
          <Link href="/capital/methodology">How we count</Link>
        </Note>
      </Container>
    </Section>
  );
}

const Note = styled.p`
  max-width: 72ch;
  margin: 24px auto 0;
  color: var(--v2-text-subtle);
  font-size: 13px;
  line-height: 1.6;
  text-align: center;
  text-wrap: balance;

  a {
    border-radius: 3px;
    color: var(--v2-text-muted);
    text-decoration: underline;
    text-decoration-color: var(--v2-rule-strong);
    text-underline-offset: 3px;
    ${focusRing}
  }

  a:hover {
    color: var(--v2-text);
  }
`;
