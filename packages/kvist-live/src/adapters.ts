/**
 * ORM-agnostic transaction runners for KvistDB reactive queries.
 *
 * Any PostgreSQL ORM/query builder that supports interactive transactions on one pinned
 * connection plugs in here with ~15 lines of code.
 */

import type { Pool, PoolClient } from "pg";

export interface RawQueryRow {
  [col: string]: unknown;
}

export interface TransactionContext<TTx> {
  /** The ORM / query-builder transaction handle passed straight to user handlers. */
  trx: TTx;
  /** Execute a raw SQL statement on the exact same pinned DB connection & transaction. */
  execRaw: (sql: string, params?: unknown[]) => Promise<RawQueryRow[]>;
}

export interface TransactionRunner<TTx> {
  /** Run `fn` inside a PostgreSQL transaction on a single pinned connection. */
  runInTransaction<T>(fn: (ctx: TransactionContext<TTx>) => Promise<T>): Promise<T>;
  /**
   * Optional mutation helper that returns the exact KvistDB `CommitId` created by the transaction
   * by querying `kvist_last_commit()` on the same connection right after `COMMIT`.
   */
  runMutation?<T>(
    fn: (ctx: TransactionContext<TTx>) => Promise<T>,
  ): Promise<{ result: T; commitId: number | null }>;
  /** Run a standalone raw SQL query (such as `kvist_unregister_read_set`). */
  execRaw(sql: string, params?: unknown[]): Promise<RawQueryRow[]>;
  /** Size of the connection pool. If it is missing, a page loads one live query at a time. */
  readonly maxConnections?: number;
  /** Close the connections. Called only on runners the engine got from `connect`. */
  close?(): Promise<void>;
}

export interface KyselyCompiledRaw {
  readonly query: { readonly kind: "RawNode" };
  readonly queryId: { readonly queryId: string };
  readonly sql: string;
  readonly parameters: readonly unknown[];
}

export interface KyselyTrxLike {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  executeQuery<R = RawQueryRow>(compiled: any): Promise<{ rows: R[] }>;
}

/**
 * Minimal structural type matching Kysely's `Kysely<DB>` & `Transaction<DB>` without requiring
 * a hard runtime import of `kysely` for users who prefer Drizzle or raw `pg`.
 */
export interface KyselyLike<TTrx extends KyselyTrxLike = KyselyTrxLike> {
  transaction(): {
    execute<T>(callback: (trx: TTrx) => Promise<T>): Promise<T>;
  };
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  executeQuery<R = RawQueryRow>(compiled: any): Promise<{ rows: R[] }>;
  destroy?(): Promise<void>;
}

export interface PoolOptions {
  /** The `max` of the connection pool, so that a page can load live queries in parallel. */
  maxConnections?: number;
}

/** The pool size, from a `pg.Pool` or a `postgres` client. */
function sizeOf(pool: unknown): number | undefined {
  const max = (pool as { options?: { max?: unknown } } | null | undefined)?.options?.max;
  return typeof max === "number" ? max : undefined;
}

function makeCompiledRaw(sql: string, parameters: readonly unknown[] = []): KyselyCompiledRaw {
  return {
    sql,
    parameters,
    query: { kind: "RawNode" },
    queryId: { queryId: "kvist_live_raw" },
  };
}

/**
 * First-class adapter for **Kysely** (`Kysely<Database>`).
 * Passes the real typed `Transaction<Database>` directly to every live query handler!
 * Kysely hides its pool, so pass `{ maxConnections: pool.options.max }` for parallel page loads.
 */
export function kyselyAdapter<TTrx extends KyselyTrxLike>(
  db: KyselyLike<TTrx>,
  { maxConnections }: PoolOptions = {},
): TransactionRunner<TTrx> {
  return {
    maxConnections,
    runInTransaction<T>(fn: (ctx: TransactionContext<TTrx>) => Promise<T>): Promise<T> {
      return db.transaction().execute(async (trx) => {
        return fn({
          trx,
          execRaw: async (sql, params = []) => {
            const res = await trx.executeQuery<RawQueryRow>(makeCompiledRaw(sql, params));
            return res.rows;
          },
        });
      });
    },
    async execRaw(sql, params = []) {
      const res = await db.executeQuery<RawQueryRow>(makeCompiledRaw(sql, params));
      return res.rows;
    },
    close: async () => db.destroy?.(),
  };
}

/**
 * Minimal structural type matching **Drizzle ORM** (`drizzle(pool)` with `node-postgres`).
 */
export interface DrizzleLike<TTx = unknown> {
  /** The pool or client that Drizzle was made with. */
  readonly $client?: unknown;
  transaction<T>(callback: (tx: TTx) => Promise<T>): Promise<T>;
  execute(query: unknown): Promise<{ rows: RawQueryRow[] } | RawQueryRow[]>;
}

export interface DrizzleTxLike {
  execute(query: unknown): Promise<{ rows: RawQueryRow[] } | RawQueryRow[]>;
}

/**
 * First-class adapter for **Drizzle ORM** (`drizzle-orm/node-postgres` or `postgres-js`).
 * Pass Drizzle's `sql.raw` builder (or a custom parameter formatter) as `buildRaw`.
 * Inside `connect`, also pass `close` (such as `() => pool.end()`): Drizzle cannot close its pool.
 */
export function drizzleAdapter<TTx extends DrizzleTxLike>(
  db: DrizzleLike<TTx>,
  buildRaw: (sqlText: string, params: unknown[]) => unknown,
  close?: () => Promise<void>,
  { maxConnections = sizeOf(db.$client) }: PoolOptions = {},
): TransactionRunner<TTx> {
  const unwrap = (res: { rows: RawQueryRow[] } | RawQueryRow[]): RawQueryRow[] =>
    Array.isArray(res) ? res : res.rows;

  return {
    maxConnections,
    runInTransaction<T>(fn: (ctx: TransactionContext<TTx>) => Promise<T>): Promise<T> {
      return db.transaction(async (tx) => {
        return fn({
          trx: tx,
          execRaw: async (sqlText, params = []) => unwrap(await tx.execute(buildRaw(sqlText, params))),
        });
      });
    },
    async execRaw(sqlText, params = []) {
      return unwrap(await db.execute(buildRaw(sqlText, params)));
    },
    close,
  };
}

/**
 * Keep Node running when the database closes a connection, such as when a branch is deleted.
 *
 * `pg` reports this with an `error` event on the client while it is in use and on the pool while
 * it is idle, and Node exits if nobody listens. The query still fails, and the pool opens a new
 * connection next time. `pgPoolAdapter` does this for you; call it on pools you pass to Kysely or
 * Drizzle.
 */
export function surviveLostConnections(pool: Pool): Pool {
  const seen = new WeakSet<PoolClient>();
  pool.on("error", () => {});
  pool.on("acquire", (client) => {
    if (seen.has(client)) return;
    seen.add(client);
    client.on("error", () => {});
  });
  return pool;
}

/**
 * First-class adapter for raw **`pg.Pool`** (works standalone or wrapped by any custom DAL).
 */
export function pgPoolAdapter(pool: Pool): TransactionRunner<PoolClient> {
  surviveLostConnections(pool);
  return {
    maxConnections: sizeOf(pool),
    async runInTransaction<T>(fn: (ctx: TransactionContext<PoolClient>) => Promise<T>): Promise<T> {
      const client = await pool.connect();
      try {
        await client.query("BEGIN");
        const out = await fn({
          trx: client,
          execRaw: async (sql, params = []) => {
            const res = await client.query(sql, params);
            return res.rows as RawQueryRow[];
          },
        });
        await client.query("COMMIT");
        return out;
      } catch (err) {
        try {
          await client.query("ROLLBACK");
        } catch {
          // ignore rollback error on broken socket
        }
        throw err;
      } finally {
        client.release();
      }
    },
    async runMutation<T>(
      fn: (ctx: TransactionContext<PoolClient>) => Promise<T>,
    ): Promise<{ result: T; commitId: number | null }> {
      const client = await pool.connect();
      try {
        const beforeRes = await client.query("SELECT kvist_last_commit() AS cid");
        const beforeLast = Number(beforeRes.rows[0]?.cid ?? 0);
        await client.query("BEGIN");
        const result = await fn({
          trx: client,
          execRaw: async (sql, params = []) => {
            const res = await client.query(sql, params);
            return res.rows as RawQueryRow[];
          },
        });
        await client.query("COMMIT");
        const afterRes = await client.query(
          "SELECT kvist_last_commit() AS last_cid, kvist_current_commit() AS cur_cid",
        );
        const afterLast = Number(afterRes.rows[0]?.last_cid ?? 0);
        const afterCur = Number(afterRes.rows[0]?.cur_cid ?? 0);
        const commitId =
          Number.isFinite(afterLast) && afterLast > 0 && afterLast !== beforeLast
            ? afterLast
            : Number.isFinite(afterCur) && afterCur > 0
              ? afterCur
              : null;
        return { result, commitId };
      } catch (err) {
        try {
          await client.query("ROLLBACK");
        } catch {
          // ignore rollback error on broken socket
        }
        throw err;
      } finally {
        client.release();
      }
    },
    async execRaw(sql, params = []) {
      const res = await pool.query(sql, params);
      return res.rows as RawQueryRow[];
    },
    close: () => pool.end(),
  };
}
