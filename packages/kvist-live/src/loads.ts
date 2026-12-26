/** Decides how many live queries run on one database pool. Internal: not exported. */

const MAX_LOADS = 8;

/**
 * How many live queries may run at the same time so that a page can load several in parallel.
 *
 * This stays below half of the pool, so that one page never takes most of it. A pool of unknown
 * size gets no parallel loads.
 */
export function loadLimit(poolSize: number | undefined, wanted: number | undefined): number {
  if (poolSize === undefined) return 1;
  const limit = Math.min(wanted ?? Math.min(MAX_LOADS, (poolSize - 1) / 2), poolSize - 2);
  return Math.max(1, Math.floor(limit));
}

interface Turn {
  /** Everybody who waits for this query. */
  pages: Set<unknown>;
  start: (page: unknown) => void;
}

/**
 * Lets every page run one query as soon as it wants to, and more only while fewer than `limit`
 * run in total.
 *
 * A first query has to wait in one case: pages run extra queries and only one connection is left.
 * A handler that needs a second connection can then still get it, so the running queries finish.
 */
export class LoadGate {
  private total = 0;
  private readonly running = new Map<unknown, number>();
  private readonly waiting = new Map<unknown, Turn[]>();
  /** Pages that wait and run nothing. */
  private readonly idle = new Set<unknown>();
  /** The turns that wait, by their `pages`. */
  private readonly turns = new Map<Set<unknown>, Turn>();

  constructor(
    private readonly limit: number,
    private readonly poolSize = Number.POSITIVE_INFINITY,
  ) {}

  /** Runs `job` as soon as it is the turn of one of `pages`. More of them can `join` later. */
  async run<T>(pages: Set<unknown>, job: () => Promise<T>): Promise<T> {
    const startedFor = await new Promise<unknown>((start) => {
      const turn: Turn = { pages, start };
      this.turns.set(pages, turn);
      for (const page of pages) this.addToLine(page, turn);
      this.startNext();
    });
    try {
      return await job();
    } finally {
      this.finish(startedFor);
    }
  }

  /** `page` waits for the same job, so it must not depend on the turns of the other pages. */
  join(page: unknown, pages: Set<unknown>): void {
    if (pages.has(page)) return;
    pages.add(page);
    const turn = this.turns.get(pages);
    if (!turn) return;
    this.addToLine(page, turn);
    this.startNext();
  }

  private addToLine(page: unknown, turn: Turn): void {
    const line = this.waiting.get(page);
    if (line) line.push(turn);
    else this.waiting.set(page, [turn]);
    if (!this.running.has(page)) this.idle.add(page);
  }

  private finish(page: unknown): void {
    this.total -= 1;
    const left = this.running.get(page)! - 1;
    if (left > 0) {
      this.running.set(page, left);
    } else {
      this.running.delete(page);
      if (this.waiting.has(page)) this.idle.add(page);
    }
    this.startNext();
  }

  private startNext(): void {
    while (this.waiting.size > 0) {
      const extra = this.total - this.running.size;
      const [idlePage] = this.idle;
      if (this.idle.size > 0) {
        if (extra > 0 && this.total >= this.poolSize - 1) return;
        this.startOne(idlePage);
      } else {
        if (this.total >= this.limit) return;
        const [page] = this.waiting.keys();
        this.startOne(page);
      }
    }
  }

  private startOne(page: unknown): void {
    const line = this.waiting.get(page)!;
    const turn = line[0]!;
    // Pages take turns: this one goes to the end of the line.
    this.waiting.delete(page);
    this.waiting.set(page, line);
    for (const waiting of turn.pages) {
      const rest = this.waiting.get(waiting)!.filter((t) => t !== turn);
      if (rest.length > 0) {
        this.waiting.set(waiting, rest);
      } else {
        this.waiting.delete(waiting);
        this.idle.delete(waiting);
      }
    }
    this.turns.delete(turn.pages);
    this.idle.delete(page);
    this.running.set(page, (this.running.get(page) ?? 0) + 1);
    this.total += 1;
    turn.start(page);
  }
}
