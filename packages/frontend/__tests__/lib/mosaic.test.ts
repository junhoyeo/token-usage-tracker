import { readdirSync } from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { cellsPath } from "@/lib/mosaic/cells";
import { markBar, markMosaic } from "@/lib/mosaic/marks";
import marks from "@/lib/mosaic/marks.generated.json";

/** The cells a path covers, as "x,y". */
function cells(d: string): string[] {
  return [...d.matchAll(/M(\d+) (\d+)\.5h(\d+)/g)].flatMap(([, x, y, length]) =>
    Array.from({ length: Number(length) }, (_, i) => `${Number(x) + i},${y}`),
  );
}

const CLAUDE = "/assets/v2/models/claude.svg";

describe("mosaics", () => {
  it("turns filled cells into one line per run", () => {
    expect(cellsPath(4, 2, (x, y) => y === 0 || x === 2)).toBe("M0 0.5h4M2 1.5h1");
  });

  it.each([1, 2, 63, 110, 385, 837, 1406])("draws a mark with exactly %i cells", (count) => {
    const drawn = cells(markMosaic(CLAUDE, count).cells);
    expect(drawn).toHaveLength(count);
    expect(new Set(drawn).size).toBe(count);
  });

  it("draws a bigger mark for a bigger number", () => {
    expect(markMosaic(CLAUDE, 837).columns).toBeGreaterThan(markMosaic(CLAUDE, 385).columns);
  });

  it("keeps the colours of a mark that has several, each cell in one of them", () => {
    const mistral = markMosaic("/assets/v2/models/mistral.svg", 400);
    const painted = mistral.paints.flatMap((paint) => cells(paint.path));
    expect(mistral.paints.length).toBeGreaterThan(2);
    expect(painted.sort()).toEqual(cells(mistral.cells).sort());
  });

  it("draws a bar column by column, in the main colour of the mark", () => {
    const bar = markBar("/assets/v2/orgs/anthropic.webp", 65, 3);
    expect(cells(bar.cells)).toHaveLength(65);
    expect([bar.columns, bar.rows]).toEqual([22, 3]);
    expect(cells(bar.cells)).not.toContain("21,2");
    expect(bar.shades[1]).toBe("#d97757");
  });

  it("falls back to a grey block for an unknown mark", () => {
    const unknown = markMosaic("/assets/v2/models/unknown.svg", 50);
    expect(cells(unknown.cells)).toHaveLength(50);
    expect(unknown.shades).toEqual(markBar(null, 50, 3).shades);
  });

  it("knows every mark image, and the shape of every model mark", () => {
    const images = ["models", "orgs"].flatMap((folder) => {
      const directory = path.join(process.cwd(), "public/assets/v2", folder);
      return readdirSync(directory).filter((file) => /\.(svg|webp)$/.test(file)).map((file) => `/assets/v2/${folder}/${file}`);
    });
    expect(Object.keys(marks).sort()).toEqual(images.sort());
    for (const [image, mark] of Object.entries(marks)) expect("shape" in mark, image).toBe(image.endsWith(".svg"));
  });
});
