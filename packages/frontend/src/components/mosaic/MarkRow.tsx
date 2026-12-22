"use client";

import Link from "next/link";
import type { CSSProperties } from "react";
import styled from "styled-components";
import type { LogoMosaic as LogoMosaicData } from "@/lib/mosaic/marks";
import { LogoMosaic } from "./LogoMosaic";

export interface MarkRowItem {
  key: string;
  href: string;
  mark: LogoMosaicData;
  name: string;
  /** What the size of the mark says, and more. Every item has the same number of lines. */
  lines: string[];
}

/** Marks next to each other, their cells the same size, so the marks compare. */
export function MarkRow({ items, prefetch }: { items: MarkRowItem[]; prefetch?: false }) {
  const columns = items.reduce((sum, { mark }) => sum + mark.columns, 0);
  return (
    <Fit>
      <Marks style={{ "--columns": columns, "--gaps": items.length - 1, "--lines": items[0].lines.length } as CSSProperties}>
        {items.map(({ key, href, mark, name, lines }) => (
          <li key={key}>
            <MarkLink href={href} prefetch={prefetch}>
              <LogoMosaic mosaic={mark} />
              <b>{name}</b>
              {lines.map((line, i) => (
                <span key={i}>{line}</span>
              ))}
            </MarkLink>
          </li>
        ))}
      </Marks>
    </Fit>
  );
}

const Fit = styled.div`
  container-type: inline-size;
`;

/*
 * One cell size for every mark. It is the largest that fits them in a row, with room for the labels,
 * which are wider than the smallest marks.
 * In a row they stand on a lit horizon; narrow screens wrap them and keep only the light.
 */
const Marks = styled.ul`
  --gap: 40px;
  --room: calc(100cqw - var(--gaps) * var(--gap) - 96px);
  --cell: calc(var(--room) / var(--columns));
  --label: calc(44px + 20px * var(--lines));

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

const MarkLink = styled(Link)`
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

  &:focus-visible {
    outline: 2px solid var(--v2-focus);
    outline-offset: 3px;
  }

  b {
    margin-top: 24px;
    color: var(--v2-text);
    font-weight: 500;
  }

  > span {
    min-height: 20px;
  }

  &:hover {
    color: var(--v2-text);
  }
`;
