/** Cells within this distance of the pointer light up. */
export const POINTER_RADIUS = 13;

const GLINT_PERIOD = 5200;
const GLINT_TRAVEL = 330;
const GLINT_WIDTH = 13;
const SPARKLING = 0.1;

/** A fixed number from 0 to 1 for each cell. */
function chance(x: number, y: number, seed: number): number {
  const n = Math.sin(x * 127.1 + y * 311.7 + seed * 74.7) * 43758.5453;
  return n - Math.floor(n);
}

/**
 * What a mosaic cell's colour is multiplied by at `time` (ms): a slow shimmer around 1, and a glint
 * that sweeps along the diagonal. With cellSparkle, this is the effect of the dots on junho.io. `x`
 * counts from the left edge of the page, so one glint crosses a whole row of mosaics.
 */
export function cellLight(x: number, y: number, time: number): number {
  const shimmer = 0.16 * Math.sin(time * 0.0011 + x * 0.075 + y * 0.098) + 0.1 * Math.sin(time * 0.00072 - (x + y) * 0.018);
  const glint = ((time % GLINT_PERIOD) / GLINT_PERIOD) * GLINT_TRAVEL - 3 * GLINT_WIDTH;
  return 1 + shimmer + 0.5 * Math.exp(-(((x + y - glint) / GLINT_WIDTH) ** 2));
}

/** How far a cell turns white at `time`, from 0 to 1. One cell in ten sparkles, each at its own pace. */
export function cellSparkle(x: number, y: number, time: number): number {
  if (chance(x, y, 1) >= SPARKLING) return 0;
  const own = chance(x, y, 2);
  return 0.65 * Math.sin(time * (0.0011 + own * 0.0008) + own * Math.PI) ** 2;
}
