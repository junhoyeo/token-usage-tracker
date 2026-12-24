"use client";

import Link from "next/link";
import type { CSSProperties } from "react";
import styled from "styled-components";
import type { HomeModels } from "@/lib/explore/home";
import { percent, periodLabel, wholeNumber } from "./format";
import { LogoMosaic } from "./LogoMosaic";
import { Arrow, CenteredHead, Container, focusRing, Lead, Section, SectionTitle, TextLink } from "./primitives";

export function ModelsSection({ data }: { data: HomeModels | null }) {
  if (!data) return null;
  const { models, peoplePerCell, coverage } = data;
  const [top] = models;
  const columns = models.reduce((sum, { mark }) => sum + mark.columns, 0);

  return (
    <Section aria-labelledby="home-models-title">
      <Container>
        <CenteredHead>
          <SectionTitle id="home-models-title">
            {percent(top.adoption)} of Tokscale users run {top.name}.
          </SectionTitle>
          <Lead>
            The most used model of each lab. Each square is {peoplePerCell === 1 ? "one person" : `${peoplePerCell} people`}{" "}
            who used it in the {periodLabel(coverage.period).toLowerCase()}.
          </Lead>
          <TextLink href="/models">
            Compare all models <Arrow />
          </TextLink>
        </CenteredHead>
        <Fit>
          <Marks style={{ "--columns": columns, "--gaps": models.length - 1 } as CSSProperties}>
            {models.map((model) => (
              <li key={model.key}>
                <ModelLink href={`/models/${encodeURIComponent(model.key)}`} prefetch={false}>
                  <LogoMosaic mosaic={model.mark} />
                  <b>{model.name}</b>
                  <span>
                    {wholeNumber(model.activeUsers)} people, {percent(model.adoption)}
                  </span>
                </ModelLink>
              </li>
            ))}
          </Marks>
        </Fit>
      </Container>
    </Section>
  );
}

const Fit = styled.div`
  container-type: inline-size;
`;

/*
 * One cell size for every mark, so their sizes compare. It is the largest that fits them in a row,
 * with room for the labels, which are wider than the smallest marks.
 * In a row they stand on a lit horizon; narrow screens wrap them and keep only the light.
 */
const Marks = styled.ul`
  --gap: 40px;
  --room: calc(100cqw - var(--gaps) * var(--gap) - 96px);
  --cell: calc(var(--room) / var(--columns));
  --label: 64px;

  position: relative;
  display: flex;
  gap: 40px var(--gap);
  align-items: flex-end;
  justify-content: center;
  margin: 0;
  padding: 0;
  list-style: none;

  @supports (width: round(down, 1px, 1px)) {
    --cell: round(down, var(--room) / var(--columns), 1px);
  }

  &::before,
  &::after {
    position: absolute;
    z-index: -1;
    left: 50%;
    width: min(100vw, 1600px);
    transform: translateX(-50%);
    content: "";
    pointer-events: none;
  }

  &::before {
    bottom: var(--label);
    height: 480px;
    background: radial-gradient(50% 100% at 50% 100%, rgba(0, 102, 230, 0.62), rgba(0, 102, 230, 0.2) 48%, transparent 78%);
  }

  &::after {
    bottom: calc(var(--label) - 1px);
    height: 1px;
    background: linear-gradient(90deg, transparent 6%, rgba(117, 182, 255, 0.95) 50%, transparent 94%);
  }

  @media (max-width: 960px) {
    --gap: 32px;
    --cell: 5px;

    flex-wrap: wrap;

    &::before {
      top: -10%;
      bottom: 0;
      height: auto;
      background: radial-gradient(60% 50% at 50% 40%, rgba(0, 102, 230, 0.4), transparent);
    }

    &::after {
      content: none;
    }
  }

  @media (max-width: 520px) {
    --gap: 20px;
    --cell: 4px;
  }

  @media (max-width: 374px) {
    --cell: 3px;
  }
`;

const ModelLink = styled(Link)`
  display: flex;
  flex-direction: column;
  align-items: center;
  border-radius: 4px;
  color: var(--v2-text-muted);
  font-size: 14px;
  line-height: 20px;
  font-variant-numeric: tabular-nums;
  text-decoration: none;
  white-space: nowrap;
  ${focusRing}

  b {
    margin-top: 24px;
    color: var(--v2-text);
    font-weight: 500;
  }

  &:hover {
    color: var(--v2-text);
  }
`;
