"use client";

import { MarkRow } from "@/components/mosaic/MarkRow";
import type { HomeModels } from "@/lib/explore/home";
import { percent, periodLabel, wholeNumber } from "./format";
import { Arrow, CenteredHead, Container, Lead, Section, SectionTitle, TextLink } from "./primitives";

export function ModelsSection({ data }: { data: HomeModels | null }) {
  if (!data) return null;
  const { models, peoplePerCell, coverage } = data;
  const [top] = models;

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
        <MarkRow
          prefetch={false}
          items={models.map(({ key, name, mark, activeUsers, adoption }) => ({
            key,
            name,
            mark,
            href: `/models/${encodeURIComponent(key)}`,
            lines: [`${wholeNumber(activeUsers)} people, ${percent(adoption)}`],
          }))}
        />
      </Container>
    </Section>
  );
}
