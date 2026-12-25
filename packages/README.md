# KvistDB Reactive TypeScript & React SDK (`@kvist/live` + `@kvist/react`)

Convex-grade whole-function reactivity, atomic commit snapshots, commit-aware optimistic updates, live UI time-travel scrubbing, and CoW branch preview — over standard PostgreSQL wire with **Kysely, Drizzle, raw `pg`, and tRPC**.

## Architecture

KvistDB exposes 4 lightweight SQL primitives over standard PostgreSQL wire protocol:

- `SET [LOCAL] kvist.as_of_commit = <commit_id | 'latest'>` — pins every query in the transaction to one atomic `CommitId` snapshot and pins `NOW()` / `CURRENT_DATE` to that commit's DAG timestamp.
- `SET [LOCAL] kvist.track_reads = on` — accumulates all `PREFIX_ROW`, `PREFIX_IDX`, `PREFIX_FTS`, `PREFIX_GIN`, `PREFIX_VEC`, and `PREFIX_CAT_*` keys/ranges touched across all queries in the transaction.
- `SELECT kvist_register_read_set($1)` / `kvist_unregister_read_set($1)` — registers the unioned `ReadSet` in KvistDB's in-memory matcher (returning key/range counts and any unindexed `fullTableScans`).
- `LISTEN kvist_reactive` — pushes post-`fsync` invalidation batches `{ branch, commitId, invalidated, tables, ddl, resync }` only for subscriptions whose read data actually intersected the commit's writes.

## Quick Start (Kysely + React)

```ts
import { Kysely, PostgresDialect } from "kysely";
import { Pool } from "pg";
import { createKvistLive, kyselyAdapter, KvistLiveSession } from "@kvist/live";

const connectionString = process.env.DATABASE_URL!;
const db = new Kysely<Database>({
  dialect: new PostgresDialect({ pool: new Pool({ connectionString }) }),
});

export const kvistLive = createKvistLive({
  runner: kyselyAdapter(db),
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

## ORM Adapters

- **Kysely:** `kyselyAdapter(db)`
- **Drizzle:** `drizzleAdapter(db, (sqlText, params) => ...)`
- **Raw `pg.Pool`:** `pgPoolAdapter(pool)`
- **tRPC v11:** `toTrpcSubscription(kvistLive, queryDef, { input, auth, signal })`

## Running Tests

```bash
cargo build -p kvist-db --bin kvistdb
cd packages && bun install && bun run typecheck && bun test
```
