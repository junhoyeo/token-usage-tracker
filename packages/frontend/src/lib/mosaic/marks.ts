/**
 * Company and model marks drawn with an exact number of cells, for charts where a cell is a
 * quantity. Call these on the server: the bitmaps are too big for the browser, the paths are not.
 */
import { cellsPath } from "./cells";
import marks from "./marks.generated.json";

/** Side of a bitmap (scripts/marks/build_marks.py). */
const BITMAP_SIZE = 96;
/** Samples per cell and direction when a mark is scaled down to cells. */
const SAMPLES = 6;

/** The cells of a black and white mark. */
const STEEL = "#8a96a8";

interface Mark {
  /** None for a black and white mark. */
  colors: string[];
  shape: string;
  /** For a mark with several colours, one bitmap per colour. */
  layers?: string[];
}

export interface LogoMosaic {
  columns: number;
  rows: number;
  /** The cells that count, and their gradient from the bottom left to the top right. */
  cells: string;
  shades: string[];
  /** The colour of the light around the mosaic. Null for a dark one. */
  glow: string | null;
  /** For a mark with several colours, the cells of each one. */
  paints: Array<{ color: string; path: string }>;
}

/** A deep, a plain and a light shade of a colour. */
function shades(color: string): string[] {
  const mix = (target: number, amount: number) =>
    `#${[1, 3, 5]
      .map((at) => {
        const channel = Number.parseInt(color.slice(at, at + 2), 16);
        return Math.round(channel + (target - channel) * amount)
          .toString(16)
          .padStart(2, "0");
      })
      .join("")}`;
  return [mix(0, 0.35), color, mix(255, 0.22)];
}

function find(src: string | null): Mark | undefined {
  return src ? (marks as Record<string, Mark>)[src] : undefined;
}

/** The main colour of the mark at `src`. */
export function markColor(src: string | null): string {
  return find(src)?.colors[0] ?? STEEL;
}

/** How much of each cell a bitmap covers (0 to 1) on a grid of `side` x `side` cells. */
function coverage(encoded: string, side: number): number[] {
  const bitmap = Buffer.from(encoded, "base64");
  const at = (cell: number, sample: number) => Math.floor(((cell + (sample + 0.5) / SAMPLES) * BITMAP_SIZE) / side);
  return Array.from({ length: side * side }, (_, index) => {
    let ink = 0;
    for (let sy = 0; sy < SAMPLES; sy++) {
      const y = at(Math.floor(index / side), sy);
      for (let sx = 0; sx < SAMPLES; sx++) {
        const x = at(index % side, sx);
        ink += (bitmap[(y * BITMAP_SIZE + x) >> 3] >> (7 - (x & 7))) & 1;
      }
    }
    return ink / SAMPLES ** 2;
  });
}

/** The colour of each cell of a mark with several colours, else null. */
function cellColors({ colors, layers }: Mark, side: number): string[] | null {
  if (!layers) return null;
  const ink = layers.map((layer) => coverage(layer, side));
  return ink[0].map((_, cell) => colors[ink.reduce((best, layer, i) => (layer[cell] > ink[best][cell] ? i : best), 0)]);
}

/** One path per colour, over the cells that have one. */
function paint(columns: number, rows: number, colorAt: (x: number, y: number) => string | null): LogoMosaic["paints"] {
  const cells = Array.from({ length: columns * rows }, (_, i) => colorAt(i % columns, Math.floor(i / columns)));
  const colors = new Set(cells.filter((color) => color !== null));
  return [...colors].map((color) => ({
    color,
    path: cellsPath(columns, rows, (x, y) => cells[y * columns + x] === color),
  }));
}

/** A bar of exactly `count` cells in the main colour of the mark at `src`, filled column by column. */
export function markBar(src: string | null, count: number, rows: number): LogoMosaic {
  const columns = Math.ceil(count / rows);
  const cells = cellsPath(columns, rows, (x, y) => x * rows + y < count);
  return { columns, rows, cells, shades: shades(markColor(src)), glow: null, paints: [] };
}

/** The mark at `src` drawn with exactly `count` cells: more cells, bigger mark. An unknown one is a block. */
export function markMosaic(src: string | null, count: number): LogoMosaic {
  const mark = find(src);
  let side = Math.ceil(Math.sqrt(count));
  if (!mark) return markBar(src, count, side);
  let ink = coverage(mark.shape, side);
  while (ink.filter((amount) => amount >= 0.5).length < count && side < BITMAP_SIZE) {
    ink = coverage(mark.shape, ++side);
  }
  const inkiest = ink
    .map((amount, cell) => ({ amount, cell }))
    .sort((a, b) => b.amount - a.amount || a.cell - b.cell)
    .slice(0, count);
  const drawn = new Set(inkiest.map(({ cell }) => cell));
  const colors = cellColors(mark, side);

  // Crop to the drawn cells, so a mark stands on its lowest one.
  const xs = inkiest.map(({ cell }) => cell % side);
  const ys = inkiest.map(({ cell }) => Math.floor(cell / side));
  const [left, top] = [Math.min(...xs), Math.min(...ys)];
  const columns = Math.max(...xs) - left + 1;
  const rows = Math.max(...ys) - top + 1;
  const cellAt = (x: number, y: number) => (y + top) * side + x + left;
  return {
    columns,
    rows,
    cells: cellsPath(columns, rows, (x, y) => drawn.has(cellAt(x, y))),
    shades: shades(mark.colors.length === 1 ? mark.colors[0] : STEEL),
    glow: mark.colors[0] ?? null,
    paints: colors ? paint(columns, rows, (x, y) => (drawn.has(cellAt(x, y)) ? colors[cellAt(x, y)] : null)) : [],
  };
}
