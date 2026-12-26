/** Decides how many live queries run on one database pool. Internal: not exported. */

const MAX_LOADS = 8;

/**
 * How many live queries may run at the same time so that a page can load several in parallel.
 *
 * A handler that takes a second connection while its transaction is open waits forever if other
 * handlers hold all of them. So this stays below half of the pool, which is safe even if every
 * handler takes two more, and a pool of unknown size gets no parallel loads.
 */
export function loadLimit(poolSize: number | undefined, wanted: number | undefined): number {
  let limit = wanted ?? (poolSize === undefined ? 1 : Math.min(MAX_LOADS, (poolSize - 1) / 2));
  if (poolSize !== undefined) limit = Math.min(limit, poolSize - 1);
  return Math.max(1, Math.floor(limit));
}

/**
 * Lets every page run one query at any time, and more while fewer than `limit` run in total.
 *
 * If all pages together need more than `limit`, each runs only one: a page's first query waits
 * until no page runs more than one. So this never uses more connections than `limit`, or than
 * pages that load one query after the other.
 */
export class LoadGate {
  private total = 0;
  private readonly running = new Map<unknown, number>();
  private readonly waiting = new Map<unknown, Array<() => void>>();
  /** Pages that wait and run nothing. */
  private readonly idle = new Set<unknown>();

  constructor(private readonly limit: number) {}

  async run<T>(page: unknown, job: () => Promise<T>): Promise<T> {
    await new Promise<void>((start) => {
      const jobs = this.waiting.get(page);
      if (jobs) jobs.push(start);
      else this.waiting.set(page, [start]);
      if (!this.running.has(page)) this.idle.add(page);
      this.startNext();
    });
    try {
      return await job();
    } finally {
      this.finish(page);
    }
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
      const hasRoom = this.total < this.limit;
      const onePerPage = this.total === this.running.size;
      const [idlePage] = this.idle;
      if (this.idle.size > 0 ? !hasRoom && !onePerPage : !hasRoom) return;
      const [page] = this.idle.size > 0 ? [idlePage] : this.waiting.keys();
      this.start(page);
    }
  }

  private start(page: unknown): void {
    const jobs = this.waiting.get(page)!;
    const job = jobs.shift()!;
    // Pages take turns: this one goes to the end of the line.
    this.waiting.delete(page);
    if (jobs.length > 0) this.waiting.set(page, jobs);
    this.idle.delete(page);
    this.running.set(page, (this.running.get(page) ?? 0) + 1);
    this.total += 1;
    job();
  }
}
