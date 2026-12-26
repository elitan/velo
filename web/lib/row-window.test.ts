import { expect, test } from "bun:test";
import { rowPieces } from "./row-window";

const drawn = (...args: Parameters<typeof rowPieces>) =>
  rowPieces(...args).flatMap((piece) => ("row" in piece ? [piece.row] : []));

/** Every row is either drawn once or counted in exactly one gap, in order. */
function expectWhole(count: number, pieces: ReturnType<typeof rowPieces>) {
  let next = 0;
  for (const piece of pieces) {
    if ("row" in piece) {
      expect(piece.row).toBe(next);
      next += 1;
    } else {
      expect(piece.rows).toBeGreaterThan(0);
      next += piece.rows;
      expect(piece.before).toBe(next);
    }
  }
  expect(next).toBe(count);
}

test("a list that fits is all rows and no gaps", () => {
  expect(rowPieces(3, 0, 3, [])).toEqual([{ row: 0 }, { row: 1 }, { row: 2 }]);
  expect(rowPieces(0, 0, 0, [])).toEqual([]);
});

test("gaps stand in for the rows above and below the window", () => {
  expect(rowPieces(10, 4, 6, [])).toEqual([
    { rows: 4, before: 4 },
    { row: 4 },
    { row: 5 },
    { rows: 4, before: 10 },
  ]);
});

test("kept rows are drawn outside the window, once, and only if they exist", () => {
  expect(drawn(100, 50, 52, [10, 51, 90])).toEqual([10, 50, 51, 90]);
  expect(drawn(100, 50, 52, [-1, 100])).toEqual([50, 51]);
});

test("a window past the end of a list that got shorter shows the last rows", () => {
  expect(drawn(5, 90, 93, [])).toEqual([2, 3, 4]);
  expect(drawn(2, 90, 93, [])).toEqual([0, 1]);
});

test("the list keeps its height wherever it is scrolled", () => {
  for (const count of [1, 7, 40, 101]) {
    for (let start = 0; start < 120; start += 10) {
      expectWhole(count, rowPieces(count, start, start + 25, [start - 30, 3, 60]));
    }
  }
});

test("the number of drawn rows does not grow with the list", () => {
  expect(rowPieces(1_000_000, 500_000, 500_040, [3]).length).toBe(44);
});
