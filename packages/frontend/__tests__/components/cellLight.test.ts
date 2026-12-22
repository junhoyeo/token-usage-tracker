import { describe, expect, it } from "vitest";
import { cellLight, cellSparkle } from "@/components/mosaic/cellLight";

const grid = Array.from({ length: 60 * 60 }, (_, i) => [i % 60, Math.floor(i / 60)] as const);
const times = Array.from({ length: 60 }, (_, i) => i * 173);

describe("mosaic light", () => {
  it("stays close to the brand colour, and only ever brightens it a lot", () => {
    const values = grid.flatMap(([x, y]) => times.slice(0, 12).map((time) => cellLight(x, y, time)));
    expect(Math.min(...values)).toBeGreaterThan(0.7);
    expect(Math.max(...values)).toBeLessThan(1.8);
  });

  it("sparkles about one cell in ten, never to full white", () => {
    const peaks = grid.map(([x, y]) => Math.max(...times.map((time) => cellSparkle(x, y, time))));
    const share = peaks.filter((peak) => peak > 0).length / peaks.length;
    expect(share).toBeGreaterThan(0.08);
    expect(share).toBeLessThan(0.12);
    expect(Math.max(...peaks)).toBeLessThanOrEqual(0.65);
  });
});
