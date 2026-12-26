import { useCallback, useRef, useState, useSyncExternalStore, type RefObject } from "react";
import { rowPieces, type Piece } from "@/lib/row-window";

/** Up to this many rows are simply all drawn, so find-in-page sees every one of them. */
const DRAW_ALL = 100;
/** Extra rows above and below, so scrolling and tabbing always have a next row. */
const SPARE = 10;
/** The window moves in steps of this many rows, not on every scrolled pixel. */
const STEP = 10;

type View = { first: number; visible: number; rowHeight: number };

/**
 * Draws only the rows of a long list that are near the screen. All rows must have
 * the same height. Put `ref` on the element that directly holds the rows, and draw
 * each gap in `pieces` as an empty row of `gap.rows * rowHeight` pixels.
 */
export function useRowWindow<E extends HTMLElement>({
  count,
  estimate,
  keep,
}: {
  count: number;
  /** Row height in pixels until a real row has been measured. */
  estimate: number;
  /** Rows that stay, such as the focused one: focus is lost when its element goes. */
  keep: number[];
}): { ref: RefObject<E | null>; pieces: Piece[]; rowHeight: number; isPartial: boolean } {
  const ref = useRef<E>(null);
  const isPartial = count > DRAW_ALL;
  const [view] = useState<{ current: View }>(() => ({
    current: {
      first: 0,
      visible: Math.ceil(window.innerHeight / estimate),
      rowHeight: estimate,
    },
  }));

  const subscribe = useCallback(
    (notify: () => void) => {
      if (!isPartial) return () => {};
      function look() {
        const list = ref.current;
        if (!list) return;
        const now = view.current;
        const rowHeight = measureRow(list) ?? now.rowHeight;
        // Works for a list that scrolls itself and for one that scrolls with the page.
        const above = list.scrollTop - list.getBoundingClientRect().top;
        const first = Math.max(0, Math.floor(above / rowHeight / STEP) * STEP);
        const visible = Math.ceil(window.innerHeight / rowHeight);
        if (first === now.first && visible === now.visible && rowHeight === now.rowHeight) return;
        view.current = { first, visible, rowHeight };
        notify();
      }
      look();
      // Scroll events don't bubble, but the document can still capture them all.
      document.addEventListener("scroll", look, { capture: true, passive: true });
      window.addEventListener("resize", look);
      return () => {
        document.removeEventListener("scroll", look, { capture: true });
        window.removeEventListener("resize", look);
      };
    },
    [isPartial, view],
  );
  // An external store updates before the next paint, so fast scrolling shows no blank rows.
  const { first, visible, rowHeight } = useSyncExternalStore(subscribe, () => view.current);

  const start = isPartial ? Math.max(0, first - SPARE) : 0;
  const end = isPartial ? first + visible + STEP + SPARE : count;
  return { ref, pieces: rowPieces(count, start, end, keep), rowHeight, isPartial };
}

/** From one row to the next. The two in the middle are never gaps: those are few and at the edges. */
function measureRow(list: HTMLElement): number | undefined {
  const middle = list.children.length >> 1;
  const row = list.children[middle];
  const previous = list.children[middle - 1];
  if (!row || !previous) return undefined;
  const height = row.getBoundingClientRect().top - previous.getBoundingClientRect().top;
  return height > 0 ? height : undefined;
}
