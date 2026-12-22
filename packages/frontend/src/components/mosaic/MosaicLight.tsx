"use client";

import { useEffect, useRef } from "react";
import styled from "styled-components";
import type { LogoMosaic } from "@/lib/mosaic/marks";
import { cellLight, cellSparkle, POINTER_RADIUS } from "./cellLight";

const FRAME_MS = 1000 / 30;

/**
 * The cells of a logo mosaic with light playing over them, which also follows the pointer. The
 * canvas has one pixel per cell, so a frame costs very little. It rests off screen. Visitors who
 * prefer reduced motion keep the still drawing under it.
 */
export function MosaicLight({ columns, rows, cells, shades, paints }: LogoMosaic) {
  const ref = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = ref.current;
    const mosaic = canvas?.parentElement;
    const context = canvas?.getContext("2d", { willReadFrequently: true });
    if (!canvas || !mosaic || !context) return;
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;

    const gradient = context.createLinearGradient(0, rows, columns, 0);
    shades.forEach((shade, i) => gradient.addColorStop(i / (shades.length - 1), shade));
    context.clearRect(0, 0, columns, rows);
    for (const { path, color } of [{ path: cells, color: gradient }, ...paints]) {
      context.strokeStyle = color;
      context.stroke(new Path2D(path));
    }
    const frame = context.getImageData(0, 0, columns, rows);
    const still = frame.data.slice();

    let request = 0;
    let last = 0;
    let left = 0;
    const pointer = { x: 0, y: 0, inside: false, strength: 0 };

    const draw = (time: number) => {
      request = requestAnimationFrame(draw);
      if (time - last < FRAME_MS) return;
      last = time;
      pointer.strength += ((pointer.inside ? 1 : 0) - pointer.strength) * 0.22;
      for (let i = 0; i < still.length; i += 4) {
        if (still[i + 3] === 0) continue;
        const x = (i / 4) % columns;
        const y = Math.floor(i / 4 / columns);
        const near = Math.max(0, 1 - Math.hypot(x - pointer.x, y - pointer.y) / POINTER_RADIUS);
        const light = cellLight(left + x, y, time) + 0.9 * pointer.strength * near;
        const sparkle = cellSparkle(left + x, y, time);
        for (let channel = i; channel < i + 3; channel++) {
          const lit = Math.min(255, still[channel] * light);
          frame.data[channel] = lit + (255 - lit) * sparkle;
        }
      }
      context.putImageData(frame, 0, 0);
    };

    const visibility = new IntersectionObserver(([entry]) => {
      cancelAnimationFrame(request);
      if (!entry.isIntersecting) return;
      left = Math.round((entry.boundingClientRect.left / entry.boundingClientRect.width) * columns);
      request = requestAnimationFrame(draw);
    });
    visibility.observe(canvas);

    const onMove = (event: PointerEvent) => {
      const box = canvas.getBoundingClientRect();
      pointer.x = ((event.clientX - box.left) / box.width) * columns;
      pointer.y = ((event.clientY - box.top) / box.height) * rows;
      pointer.inside = true;
    };
    const onLeave = () => {
      pointer.inside = false;
    };
    mosaic.addEventListener("pointermove", onMove);
    mosaic.addEventListener("pointerleave", onLeave);

    return () => {
      cancelAnimationFrame(request);
      visibility.disconnect();
      mosaic.removeEventListener("pointermove", onMove);
      mosaic.removeEventListener("pointerleave", onLeave);
    };
  }, [columns, rows, cells, shades, paints]);

  return <Canvas ref={ref} width={columns} height={rows} />;
}

const Canvas = styled.canvas`
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  pointer-events: none;
  image-rendering: pixelated;
`;
