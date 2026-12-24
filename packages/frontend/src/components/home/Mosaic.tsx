"use client";

import type { CSSProperties, HTMLAttributes, ReactNode } from "react";
import styled from "styled-components";

/** One rounded cell with its gap. The gap is a seventh of a cell. */
const CELL = `url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 7 7'%3E%3Crect width='6' height='6' rx='1.5'/%3E%3C/svg%3E")`;

interface MosaicProps extends HTMLAttributes<HTMLDivElement> {
  columns: number;
  rows: number;
  /** Moving light over the drawing. Leave it out where brightness is data. */
  light?: ReactNode;
}

/**
 * A drawing on a grid, cut into equal rounded cells. The children are SVG, where one unit is one
 * cell. The parent sets `--cell`, the size of a cell with its gap; whole pixels keep cells sharp.
 */
export function Mosaic({ columns, rows, light, children, ...props }: MosaicProps) {
  return (
    <Cells style={{ "--columns": columns, "--rows": rows } as CSSProperties} {...props}>
      <svg viewBox={`0 0 ${columns} ${rows}`} preserveAspectRatio="none" aria-hidden="true">
        {children}
      </svg>
      {light}
    </Cells>
  );
}

const Cells = styled.div`
  position: relative;
  flex-shrink: 0;
  width: calc(var(--columns) * var(--cell));
  height: calc(var(--rows) * var(--cell));
  -webkit-mask-image: ${CELL};
  mask-image: ${CELL};
  -webkit-mask-size: var(--cell) var(--cell);
  mask-size: var(--cell) var(--cell);

  svg {
    display: block;
    width: 100%;
    height: 100%;
    shape-rendering: crispEdges;
  }
`;
