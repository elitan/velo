# KvistDB Reactive TypeScript & React SDK (`@kvist/live` + `@kvist/react`)

Convex-grade whole-function reactivity, atomic commit snapshots, commit-aware optimistic updates, live UI time-travel scrubbing, and branch preview — over standard PostgreSQL wire with **Kysely, Drizzle, raw `pg`, and tRPC**.

## Architecture

KvistDB exposes 4 lightweight SQL primitives over standard PostgreSQL wire protocol:

- `SET [LOCAL] kvist.as_of_commit = <commit_id | 'latest'>` — pins every query in the transaction to one atomic `CommitId` snapshot and pins `NOW()` / `CURRENT_DATE` to that commit's timestamp. Only commits in the connection's own branch history are accepted. By default `kvistdb` keeps 7 days of history (pruned hourly; configure with `--retention-hours`, see [Self-hosting](../docs/self-hosting.md#the-kvistdb-server)), so time travel and `forkBranchAtCommit` only reach commits within the retention window.
- `SET [LOCAL] kvist.track_reads = on` — accumulates all `PREFIX_ROW`, `PREFIX_IDX`, `PREFIX_FTS`, `PREFIX_GIN`, `PREFIX_VEC`, and `PREFIX_CAT_*` keys/ranges touched across all queries in the transaction.
- `SELECT kvist_register_read_set($1)` / `kvist_unregister_read_set($1)` — registers the unioned `ReadSet` in KvistDB's in-memory matcher (returning key/range counts and any unindexed `fullTableScans`).
- `LISTEN kvist_reactive` — for the connection's own branch only, pushes post-`fsync` invalidation batches `{ branch, commitId, invalidated, tables, ddl, resync }` only for subscriptions whose read data actually intersected the commit's writes.

## Quick Start (Kysely + React)

```ts
import { Kysely, PostgresDialect } from "kysely";
import { Pool } from "pg";
import { createKvistLive, kyselyAdapter, KvistLiveSession, surviveLostConnections } from "@kvist/live";

const connectionString = process.env.DATABASE_URL!;
const pool = surviveLostConnections(new Pool({ connectionString }));
const db = new Kysely<Database>({ dialect: new PostgresDialect({ pool }) });

export const kvistLive = createKvistLive({
  runner: kyselyAdapter(db, { maxConnections: pool.options.max }),
  connectionString,
  warnOnFullTableScan: process.env.NODE_ENV !== "production",
});

// Whole-function reactivity: auth + RBAC + indexed queries + TS logic share ONE ReadSet & CommitId!
export const dashboardQuery = kvistLive.defineQuery(
  "orders.dashboard",
  async ({ trx, input, auth }: { trx: any; input: { orgId: string }; auth: { userId: string } }) => {
    const member = await trx
      .selectFrom("org_members")
      .select(["role"])
      .where("org_id", "=", input.orgId)
      .where("user_id", "=", auth.userId)
      .executeTakeFirst();
    if (!member) throw Object.assign(new Error("Forbidden"), { code: "FORBIDDEN" });

    const orders = await trx
      .selectFrom("orders")
      .selectAll()
      .where("org_id", "=", input.orgId)
      .execute();

    return { role: member.role, orders };
  },
  { authKey: (auth) => auth.userId },
);

await kvistLive.start();
```

In React:

```tsx
import { KvistLiveProvider, useLiveQuery, useLiveMutation, KvistDevTools } from "@kvist/react";

export function Dashboard({ orgId }: { orgId: string }) {
  const dash = useLiveQuery("orders.dashboard", { orgId });
  const unread = useLiveQuery("notifications.unreadCount", { orgId });
  // Both hooks advance atomically on the exact same CommitId (zero UI tearing).
  return (
    <>
      <pre>{JSON.stringify({ dash: dash.data, unread: unread.data })}</pre>
      {process.env.NODE_ENV === "development" && <KvistDevTools />}
    </>
  );
}
```

## Branches

A connection never leaves its branch, so the engine opens a separate connection pool for each one. Branches are listed and created outside SQL, over the same socket as the `kvistdb branch` commands:

```ts
import { createKvistLive, kvistdbBranches, kyselyAdapter, surviveLostConnections } from "@kvist/live";

const branches = kvistdbBranches({ dataDir: "./kvistdb-data" }); // default: same as `kvistdb`

export const kvistLive = createKvistLive({
  runner: kyselyAdapter(db),
  connectionString, // `kvistdb branch url main`
  branches,
  connect: (url) => {
    // Node would otherwise exit when a branch is deleted while its pool is open.
    const pool = surviveLostConnections(new Pool({ connectionString: url }));
    const branchDb = new Kysely<Database>({ dialect: new PostgresDialect({ pool }) });
    return kyselyAdapter(branchDb, { maxConnections: pool.options.max });
  },
});

const { branch } = await kvistLive.forkBranchAtCommit("agent_1", await kvistLive.currentCommit());
await kvistLive.mutate((trx) => trx.deleteFrom("orders").execute(), { branch }); // main is untouched
await kvistLive.deleteBranch(branch);
```

- The branch switcher, "fork" button and commit list in `KvistDevTools` need `branches` and `connect`. Without them the engine uses only the branch in `connectionString`.
- Wrap `pg.Pool` instances passed to Kysely or Drizzle with `surviveLostConnections(pool)` so Node does not exit on an unhandled `error` event when a branch is deleted (`pgPoolAdapter` does this automatically).
- `kvistdbBranches()` can open every branch. Keep it in your backend and give each agent only its own connection string (`branches.url("agent_1")`).
- It needs `kvistdb` on the same machine. For another setup, pass your own object with the `KvistBranches` methods.

## Page Loads and the Connection Pool

The live queries on a page load in parallel if the engine knows the size of your connection pool. One page can then use up to just under half of the pool (4 of 10, at most 8). Extra queries of a page only start when no other page waits for its first one, and updates after a commit do not wait for them.

- `pgPoolAdapter` and `drizzleAdapter` find the size themselves.
- Kysely hides its pool, so pass the size: `kyselyAdapter(db, { maxConnections: pool.options.max })`. Without it, a page loads one query after the other.
- In `connect`, do the same for the pools of other branches. Each branch has its own limit.
- `maxParallelLoads` in `createKvistLive` sets another limit, up to the pool size minus two. `1` turns parallel loads off.
- With parallel loads the pool fills up sooner, so with a pool of 10 any one of these can block it earlier than with `1`: handlers and other code on the same pool that both take a second connection (six loading pages and one such transaction), handlers that hold three connections (two pages), or queries that never end (six pages). Handlers that use only `trx` and finish cannot cause this.

**Use only `trx` in a live query handler.** A query through `db` or the pool needs a second connection while the first one is held, so enough of them at once wait for each other forever. It also reads outside the snapshot, and changes to that data do not update the live query.

## ORM Adapters

- **Kysely:** `kyselyAdapter(db)`
- **Drizzle:** `drizzleAdapter(db, (sqlText, params) => ...)`. In `connect`, also pass `() => pool.end()` as the third argument.
- **Raw `pg.Pool`:** `pgPoolAdapter(pool)`
- **tRPC v11:** `toTrpcSubscription(kvistLive, queryDef, { input, auth, signal })`

## Running Tests

```bash
cargo build -p kvist-db --bin kvistdb
cd packages && bun install && bun run typecheck && bun test
```
