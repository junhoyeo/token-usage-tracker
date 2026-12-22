"use client";

import Link from "next/link";
import styled from "styled-components";
import { displayType } from "@/components/ui/displayType";
import type { HomeCapital, HomeOrg, HomeRound } from "@/lib/capital/ledger/home";
import { LogoMosaic } from "@/components/mosaic/LogoMosaic";
import { Arrow, CenteredHead, Container, focusRing, Lead, Section, SectionTitle, TextLink, VisuallyHidden } from "./primitives";

export function CapitalPreview({ data }: { data: HomeCapital | null }) {
  if (!data) return null;
  return (
    <Section aria-labelledby="home-capital-title">
      <Container>
        <CenteredHead>
          <SectionTitle id="home-capital-title">
            AI labs raised {data.total} in {data.year}.
          </SectionTitle>
          <Lead>
            Closed equity rounds, newest first. Each square is {data.billionsPerCell} billion in the round&apos;s currency.
          </Lead>
          <TextLink href="/capital/rounds">
            All funding rounds <Arrow />
          </TextLink>
        </CenteredHead>

        <Header aria-hidden="true">
          <span>Lab</span>
          <span>Raised</span>
          <span>Valuation</span>
          <span>Investors</span>
        </Header>
        <Rounds>
          {data.rounds.map((round) => (
            <Round key={round.id} round={round} />
          ))}
        </Rounds>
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

function Round({ round }: { round: HomeRound }) {
  return (
    <Row data-row-link="">
      <Lab>
        <OrgTile org={round.lab} size={40} />
        <span>
          <Link href={round.href} data-row-primary="">
            {round.lab.name}
          </Link>
          <small>{round.label}</small>
        </span>
      </Lab>
      <Amount>
        <VisuallyHidden>Raised </VisuallyHidden>
        {round.amount}
      </Amount>
      <Bar>
        <LogoMosaic mosaic={round.bar} />
      </Bar>
      <Valuation>
        {round.valuation ? (
          <>
            <At>at </At>
            {round.valuation}
            <VisuallyHidden> valuation</VisuallyHidden>
          </>
        ) : (
          <NotStated aria-hidden="true">—</NotStated>
        )}
      </Valuation>
      <Investors>
        <span aria-hidden="true">
          {round.investors.map((org) => (
            <OrgTile key={org.id} org={org} size={24} />
          ))}
        </span>
        <span>
          <VisuallyHidden>Investors: </VisuallyHidden>
          {investorNames(round)}
        </span>
      </Investors>
    </Row>
  );
}

/** "SoftBank Group, a16z and 11 more". */
function investorNames({ investors, investorCount }: HomeRound): string {
  const names = investors.map((org) => org.name);
  if (investorCount <= 3) return names.join(", ");
  return `${names.slice(0, 2).join(", ")} and ${investorCount - 2} more`;
}

function OrgTile({ org, size }: { org: HomeOrg; size: number }) {
  const src = org.logo ?? org.avatar;
  const side = org.logo ? Math.round(size * 0.62) : size;
  return (
    <Tile $size={size} aria-hidden="true">
      {/* eslint-disable-next-line @next/next/no-img-element -- small vendored marks */}
      {src ? <img src={src} alt="" width={side} height={side} loading="lazy" /> : org.monogram}
    </Tile>
  );
}

/* Narrow screens put the investors under the round; phones also stack the bar. */
const NARROW = "(max-width: 1040px)";
const PHONE = "(max-width: 640px)";
const COLUMNS = "200px 68px 246px 88px minmax(0, 1fr)";

const Header = styled.div`
  display: grid;
  grid-template-columns: ${COLUMNS};
  gap: 0 24px;
  padding: 0 16px 12px;
  color: var(--v2-text-subtle);
  font-size: 13px;

  span:nth-child(2) {
    grid-column: span 2;
  }

  @media ${NARROW} {
    display: none;
  }
`;

const Rounds = styled.ol`
  margin: 0;
  padding: 0;
  list-style: none;
`;

/* Hairlines fade out at both ends, like the horizon under the models. */
const Row = styled.li`
  display: grid;
  grid-template-areas: "lab amount bar valuation investors";
  grid-template-columns: ${COLUMNS};
  gap: 12px 24px;
  align-items: center;
  min-height: 76px;
  padding: 12px 16px;
  background-image: linear-gradient(90deg, transparent, rgba(255, 255, 255, 0.2) 25% 75%, transparent);
  background-repeat: no-repeat;
  background-size: 100% 1px;

  @media ${NARROW} {
    grid-template-areas: "lab amount bar valuation" "lab investors investors investors";
    grid-template-columns: minmax(0, 1fr) 68px 246px 88px;
    gap: 8px 16px;
    padding: 20px 0;
  }

  @media ${PHONE} {
    grid-template-areas: "lab amount" "lab valuation" "bar bar" "investors investors";
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 0 16px;
  }
`;

const Lab = styled.div`
  display: flex;
  grid-area: lab;
  gap: 12px;
  align-items: center;
  min-width: 0;

  a {
    display: block;
    color: var(--v2-text);
    font-size: 16px;
    font-weight: 600;
    text-decoration: none;
  }

  small {
    color: var(--v2-text-muted);
    font-size: 13px;
  }
`;

const Amount = styled.div`
  grid-area: amount;
  color: var(--v2-text);
  font-size: 20px;
  line-height: 24px;
  ${displayType}

  @media ${PHONE} {
    text-align: right;
  }
`;

const Bar = styled.div`
  --cell: 6px;

  grid-area: bar;

  @media ${PHONE} {
    margin-top: 16px;
  }
`;

const Valuation = styled.div`
  grid-area: valuation;
  color: var(--v2-text);
  font-size: 15px;
  font-variant-numeric: tabular-nums;

  @media ${PHONE} {
    color: var(--v2-text-muted);
    font-size: 13px;
    text-align: right;
  }
`;

/* Stands in for the column heading, which phones and tablets do not have. */
const At = styled.span`
  display: none;

  @media ${NARROW} {
    display: inline;
  }
`;

const NotStated = styled.span`
  color: var(--v2-text-subtle);

  @media ${NARROW} {
    display: none;
  }
`;

const Investors = styled.div`
  display: flex;
  grid-area: investors;
  gap: 12px;
  align-items: center;
  min-width: 0;
  color: var(--v2-text-muted);
  font-size: 14px;
  line-height: 20px;

  > span:first-child {
    display: flex;
    flex-shrink: 0;
    gap: 4px;
  }

  @media ${PHONE} {
    margin-top: 12px;
  }
`;

const Tile = styled.span<{ $size: number }>`
  display: inline-grid;
  flex-shrink: 0;
  place-items: center;
  width: ${({ $size }) => $size}px;
  height: ${({ $size }) => $size}px;
  overflow: hidden;
  border-radius: ${({ $size }) => ($size >= 32 ? 9 : 6)}px;
  background: #141922;
  color: var(--v2-text-muted);
  font-size: ${({ $size }) => Math.round($size * 0.4)}px;
  font-weight: 600;
  line-height: 1;
  outline: 1px solid var(--v2-rule);
  outline-offset: -1px;
`;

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
