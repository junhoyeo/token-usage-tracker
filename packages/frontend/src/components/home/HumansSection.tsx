"use client";

import { useMemo, useState, type CSSProperties, type PointerEvent } from "react";
import styled from "styled-components";
import { avatarSrc } from "@/lib/avatar";
import type { Coverage, DailyTokens, HumanRow } from "@/lib/explore";
import { dayGrid, HALF_WEEKS, WEEKDAYS, type HalfYear } from "./dayGrid";
import { compactNumber, dateLabel, periodLabel, wholeNumber } from "./format";
import { Mosaic } from "@/components/mosaic/Mosaic";
import { Arrow, Container, Lead, Section, SectionCopy, SectionHead, SectionTitle, TextLink } from "./primitives";

interface HumansSectionProps {
  human: HumanRow | null;
  daily: DailyTokens | null;
  coverage: Coverage | null;
}

/** Opacity of a day by its level (see dayLevel). */
const LEVEL_OPACITY = [0.14, 0.34, 0.47, 0.6, 0.74, 0.88, 1];

export function HumansSection({ human, daily, coverage }: HumansSectionProps) {
  if (!human || !daily || !coverage) return null;
  const name = human.displayName || human.username;
  const topModel = human.topModels[0];
  const topAgent = human.topAgents[0];
  const used = daily.tokens.filter((tokens) => tokens > 0).length;

  return (
    <Section aria-labelledby="home-humans-title">
      <Container>
        <Panel>
          <Head>
            <SectionCopy>
              <Title>
                <Avatar src={avatarSrc(human.avatarUrl, human.username, 56)} alt="" width={56} height={56} loading="lazy" />
                <SectionTitle id="home-humans-title">
                  {name} used AI on {used} of the last {daily.tokens.length} days.
                </SectionTitle>
              </Title>
              <Lead>
                {compactNumber(human.tokens)} tokens in the {periodLabel(coverage.period).toLowerCase()}, #{human.rank} of{" "}
                {wholeNumber(coverage.accounts)} people.
                {topModel && topAgent ? ` Most used: ${topModel.name} and ${topAgent.name}.` : null}
              </Lead>
            </SectionCopy>
            <TextLink href={`/u/${encodeURIComponent(human.username)}`} prefetch={false}>
              See the full profile <Arrow />
            </TextLink>
          </Head>
          <Year daily={daily} name={name} used={used} />
        </Panel>
      </Container>
    </Section>
  );
}

function Year({ daily, name, used }: { daily: DailyTokens; name: string; used: number }) {
  const { days, offset, weeks, biggest, halves } = useMemo(() => dayGrid(daily), [daily]);
  const [active, setActive] = useState<number | null>(null);
  const day = active === null ? null : days[active];

  return (
    <figure>
      <Fit>
        <Halves
          role="img"
          aria-label={`${name}'s tokens per day from ${dateLabel(daily.start)} to ${dateLabel(daily.end)}: usage on ${used} of ${days.length} days, most on ${dateLabel(biggest.date)} with ${compactNumber(biggest.tokens)} tokens.`}
          style={{ "--weeks": weeks } as CSSProperties}
        >
          {halves.map((half) => (
            <Half key={half.from} half={half} offset={offset} count={days.length} active={active} onActive={setActive} />
          ))}
        </Halves>
      </Fit>
      <Caption>
        {day ? (
          <>
            <b>{dateLabel(day.date)}</b> {day.tokens > 0 ? `${compactNumber(day.tokens)} tokens` : "No usage"}
          </>
        ) : (
          <>
            One square per day, brighter with more tokens. The biggest was {dateLabel(biggest.date)}, with{" "}
            {compactNumber(biggest.tokens)}.
          </>
        )}
      </Caption>
    </figure>
  );
}

interface HalfProps {
  half: HalfYear;
  offset: number;
  count: number;
  active: number | null;
  onActive: (index: number | null) => void;
}

function Half({ half, offset, count, active, onActive }: HalfProps) {
  const point = (event: PointerEvent<HTMLDivElement>) => {
    const box = event.currentTarget.getBoundingClientRect();
    const week = Math.floor(((event.clientX - box.left) / box.width) * half.weeks);
    const weekday = Math.floor(((event.clientY - box.top) / box.height) * WEEKDAYS);
    const index = (half.from + week) * WEEKDAYS + weekday - offset;
    onActive(index >= 0 && index < count ? index : null);
  };
  const cell = active === null ? -1 : active + offset - half.from * WEEKDAYS;

  return (
    <div>
      <Months>
        {half.months.map(({ label, week }) => (
          <span key={week} style={{ "--week": week } as CSSProperties}>
            {label}
          </span>
        ))}
      </Months>
      <Mosaic
        columns={half.weeks}
        rows={WEEKDAYS}
        onPointerMove={point}
        onPointerDown={point}
        // A finger leaves as it lifts; keep the day it picked.
        onPointerLeave={(event) => {
          if (event.pointerType === "mouse") onActive(null);
        }}
      >
        {half.levels.map((path, level) =>
          path ? <path key={level} d={path} stroke="#fff" strokeOpacity={LEVEL_OPACITY[level]} /> : null,
        )}
        {cell >= 0 && cell < half.weeks * WEEKDAYS ? (
          <rect x={Math.floor(cell / WEEKDAYS)} y={cell % WEEKDAYS} width={1} height={1} fill="#000" />
        ) : null}
      </Mosaic>
    </div>
  );
}

/* The main colour, in the step that keeps small white text readable. Phones get it edge to edge. */
const Panel = styled.div`
  padding: 40px 38px;
  border-radius: 12px;
  background: var(--v2-accent-strong);

  @media (max-width: 720px) {
    margin: 0 -32px;
    padding: 32px;
    border-radius: 0;
  }

  @media (max-width: 520px) {
    margin: 0 -16px;
    padding: 28px 16px;
  }
`;

const Head = styled(SectionHead)`
  h2,
  p,
  a,
  a span[aria-hidden] {
    color: #fff;
  }

  a:focus-visible {
    outline-color: #fff;
  }
`;

const Title = styled.div`
  display: flex;
  align-items: center;
  gap: 16px;

  @media (max-width: 720px) {
    flex-direction: column;
    align-items: flex-start;
  }
`;

const Avatar = styled.img`
  flex-shrink: 0;
  width: 56px;
  height: 56px;
  border-radius: 50%;
  background: rgba(255, 255, 255, 0.2);
`;

const Fit = styled.div`
  container-type: inline-size;
`;

/* The year fills the panel with the largest cells that are whole pixels. */
const Halves = styled.div`
  --across: var(--weeks);
  --cell: calc(100cqw / var(--across));

  display: flex;

  @supports (width: round(down, 1px, 1px)) {
    --cell: round(down, 100cqw / var(--across), 1px);
  }

  @media (max-width: 720px) {
    --across: ${HALF_WEEKS};

    flex-direction: column;
    gap: 16px;
  }

  touch-action: pan-y;
`;

const Months = styled.div`
  position: relative;
  height: 26px;
  color: #fff;
  font-size: 13px;
  line-height: 16px;

  span {
    position: absolute;
    top: 0;
    left: calc(var(--week) * var(--cell));
  }
`;

/* Holds two lines on phones, so the readout never moves the page. */
const Caption = styled.figcaption`
  margin-top: 16px;
  color: #fff;
  font-size: 14px;
  line-height: 20px;
  font-variant-numeric: tabular-nums;

  b {
    font-weight: 600;
  }

  @media (max-width: 720px) {
    min-height: 40px;
  }
`;
