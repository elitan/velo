import { describe, expect, it } from "bun:test";
import {
  createKvistLive,
  drizzleAdapter,
  kyselyAdapter,
  KvistLiveSession,
  pgPoolAdapter,
  type TransactionRunner,
} from "../src/index";
import { LoadGate, loadLimit } from "../src/loads";

/** A pool that hands out `size` connections, first come, first served. */
function fakePool(size: number) {
  let free = size;
  const line: Array<() => void> = [];
  return async <T>(job: () => Promise<T>): Promise<T> => {
    if (free > 0) free -= 1;
    else await new Promise<void>((resolve) => line.push(resolve));
    try {
      return await job();
    } finally {
      const next = line.shift();
      if (next) next();
      else free += 1;
    }
  };
}

describe("loadLimit", () => {
  it("stays below half of a known pool and is one for an unknown pool", () => {
    const limits = [undefined, 1, 2, 3, 5, 8, 10, 20, 100].map((size) => loadLimit(size, undefined));
    expect(limits).toEqual([1, 1, 1, 1, 2, 3, 4, 8, 8]);
  });

  it("follows `maxParallelLoads`, but always leaves two connections", () => {
    expect(loadLimit(undefined, 6)).toBe(1);
    expect(loadLimit(10, 6)).toBe(6);
    expect(loadLimit(5, 6)).toBe(3);
    expect(loadLimit(1, 6)).toBe(1);
    expect(loadLimit(10, 0)).toBe(1);
  });

  it("gets the pool size from the adapters", () => {
    const pool = { options: { max: 7 }, on: () => {} };
    expect(pgPoolAdapter(pool as any).maxConnections).toBe(7);
    expect(kyselyAdapter({} as any).maxConnections).toBeUndefined();
    expect(kyselyAdapter({} as any, { maxConnections: 7 }).maxConnections).toBe(7);
    const drizzle = (client: unknown, ...rest: any[]) =>
      drizzleAdapter({ $client: client } as any, () => "", ...rest).maxConnections;
    expect(drizzle(pool)).toBe(7);
    expect(drizzle("not a client")).toBeUndefined();
    expect(drizzle(pool, undefined, { maxConnections: 3 })).toBe(3);
  });
});

describe("LoadGate", () => {
  it("leaves a connection free while a page runs extra queries", async () => {
    let seed = 7;
    const random = (n: number) => (seed = (seed * 48271) % 2147483647) % n;
    for (const [limit, poolSize] of [
      [1, 2],
      [2, 5],
      [4, 10],
      [8, 10],
    ] as const) {
      const gate = new LoadGate(limit, poolSize);
      let total = 0;
      const running = new Map<number, number>();
      const order: Record<number, number[]> = {};
      const jobs = Array.from({ length: 400 }, async (_, i) => {
        await Bun.sleep(random(40));
        const page = random(12);
        await gate.run(new Set([page]), async () => {
          total += 1;
          running.set(page, (running.get(page) ?? 0) + 1);
          // More than one per page only up to the limit.
          if (running.get(page)! > 1) expect(total).toBeLessThanOrEqual(limit);
          if (total > poolSize - 1) expect(total).toBe(running.size);
          (order[page] ??= []).push(i);
          await Bun.sleep(random(4));
          total -= 1;
          if (running.get(page) === 1) running.delete(page);
          else running.set(page, running.get(page)! - 1);
          if (i % 50 === 0) throw new Error("job failed");
        }).catch(() => {});
      });
      await Promise.all(jobs);
      expect(total).toBe(0);
      expect(Object.values(order).flat()).toHaveLength(400);
    }
  });

  it("lets a new page in before a busy page gets more", async () => {
    // With a pool of 3, "new" has to leave the last connection free.
    const gate = new LoadGate(2, 3);
    const started: string[] = [];
    const finish: Array<() => void> = [];
    const add = (page: string) =>
      gate.run(new Set([page]), () => {
        started.push(page);
        return new Promise<void>((resolve) => finish.push(resolve));
      });
    const all = ["big", "big", "big", "big", "new"].map(add);
    await Bun.sleep(1);
    expect(started).toEqual(["big", "big"]);
    finish[0]!();
    await Bun.sleep(1);
    expect(started).toEqual(["big", "big", "new"]);
    for (let i = 1; i < 5; i++) {
      finish[i]!();
      await Bun.sleep(1);
    }
    await Promise.all(all);
  });
});

describe("a handler that takes a second connection", () => {
  // Loading one query after the other finishes when a connection is left, so this has to as well.
  for (const size of [1, 2, 5, 8, 10]) {
    for (const pages of new Set([1, 3, Math.max(1, size - 1), 20])) {
      const finishes = pages < size;
      it(`pool of ${size}, ${pages} pages${finishes ? "" : " (only `trx`: too small for more)"}`, async () => {
        for (const known of [true, false]) {
          const connect = fakePool(size);
          const execRaw = async (sql: string) => {
            await Bun.sleep(0);
            return sql.includes("kvist_current_commit") ? [{ cid: 5 }] : [];
          };
          const runner: TransactionRunner<null> = {
            maxConnections: known ? size : undefined,
            execRaw: (sql) => connect(() => execRaw(sql)),
            runInTransaction: (fn) => connect(() => fn({ trx: null, execRaw })),
          };
          const engine = createKvistLive<null, null>({ runner, connectionString: "postgresql://x" });
          const lookups = finishes;
          engine.defineQuery("q", async ({ dependsOn }) => {
            dependsOn("all");
            await Bun.sleep(1);
            // Such as a role lookup through `db` instead of `trx`.
            if (lookups) await connect(() => Bun.sleep(1));
            return Math.random();
          });
          let frames = 0;
          const loads = Array.from({ length: pages }, () => {
            const sess = new KvistLiveSession(engine, { send: () => (frames += 1) }, { auth: null });
            return Array.from({ length: 20 }, (_, i) =>
              sess.handleRawMessage(
                JSON.stringify({ type: "subscribe", subKey: `k${i}`, queryName: "q", input: i }),
              ),
            );
          });
          await Promise.all(loads.flat());
          expect(frames).toBe(pages * 20);
        }
      }, 10_000);
    }
  }
});
