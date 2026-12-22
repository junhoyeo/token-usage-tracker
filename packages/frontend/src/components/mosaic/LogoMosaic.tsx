"use client";

import { useId, type CSSProperties } from "react";
import styled from "styled-components";
import type { LogoMosaic as LogoMosaicData } from "@/lib/mosaic/marks";
import { Mosaic } from "./Mosaic";
import { MosaicLight } from "./MosaicLight";

/** A logo in its brand colours, drawn with cells that each stand for a quantity, and the light it casts. */
export function LogoMosaic({ mosaic }: { mosaic: LogoMosaicData }) {
  const id = useId();
  const { columns, rows, cells, shades, glow, paints } = mosaic;
  return (
    <Lit style={{ "--glow": glow ?? "transparent" } as CSSProperties} aria-hidden="true">
      <Mosaic columns={columns} rows={rows} light={<MosaicLight {...mosaic} />}>
        <defs>
          <linearGradient id={id} gradientUnits="userSpaceOnUse" x1={0} y1={rows} x2={columns} y2={0}>
            {shades.map((shade, i) => (
              <stop key={shade} offset={i / (shades.length - 1)} stopColor={shade} />
            ))}
          </linearGradient>
        </defs>
        <path d={cells} stroke={`url(#${id})`} />
        {paints.map(({ color, path }) => (
          <path key={color} d={path} stroke={color} />
        ))}
      </Mosaic>
    </Lit>
  );
}

/* The light sits behind every mosaic around it, not on them. */
const Lit = styled.div`
  position: relative;

  &::before {
    position: absolute;
    z-index: -1;
    inset: -60%;
    background: radial-gradient(
      closest-side,
      var(--glow),
      color-mix(in srgb, var(--glow) 58%, transparent) 28%,
      color-mix(in srgb, var(--glow) 20%, transparent) 58%,
      transparent
    );
    content: "";
    opacity: 0.4;
    pointer-events: none;
  }
`;
