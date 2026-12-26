/** One thing to draw in a long list: a row, or a gap as high as the `rows` left out. */
export type Piece = { row: number } | { rows: number; before: number };

/**
 * Which rows of a long list to draw: `start` up to `end`, plus the rows in `keep`
 * wherever they are. Gaps fill the space in between, so the list keeps its height.
 */
export function rowPieces(count: number, start: number, end: number, keep: number[]): Piece[] {
  // A list that just got shorter can end above the window. Show its last rows then.
  const to = Math.min(end, count);
  const from = Math.max(0, Math.min(start, count - (end - start)));
  const rows = new Set(keep.filter((row) => row >= 0 && row < count));
  for (let row = from; row < to; row++) rows.add(row);

  const pieces: Piece[] = [];
  let next = 0;
  for (const row of [...rows].sort((a, b) => a - b)) {
    if (row > next) pieces.push({ rows: row - next, before: row });
    pieces.push({ row });
    next = row + 1;
  }
  if (next < count) pieces.push({ rows: count - next, before: count });
  return pieces;
}
