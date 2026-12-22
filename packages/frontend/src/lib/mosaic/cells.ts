/**
 * An SVG path over the filled cells of a grid: one horizontal line per run of cells, to be drawn
 * with a stroke 1 unit wide. <Mosaic> cuts the drawing into separate cells.
 */
export function cellsPath(columns: number, rows: number, filled: (x: number, y: number) => boolean): string {
  let path = "";
  for (let y = 0; y < rows; y++) {
    let start = -1;
    for (let x = 0; x <= columns; x++) {
      const on = x < columns && filled(x, y);
      if (on && start < 0) start = x;
      if (!on && start >= 0) {
        path += `M${start} ${y}.5h${x - start}`;
        start = -1;
      }
    }
  }
  return path;
}
