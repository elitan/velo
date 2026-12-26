# KvistDB ORM & Migration Runner Compatibility Suite

Integration tests running real PostgreSQL ORMs, query builders, and migration runners against a live `kvistdb` binary with per-branch password authentication enabled.

## Covered Stacks

- **Drizzle ORM + Drizzle Kit** ([`test/drizzle.test.ts`](./test/drizzle.test.ts)):
  - Live schema push via `drizzle-kit/api` (`pushSchema`), including no-op re-push introspection parity and incremental schema diffs
  - Generated SQL migrations applied via `drizzle-orm/node-postgres/migrator` (`migrate()` + `"drizzle"."__drizzle_migrations"`)
  - Nested relational queries (`db.query.*.findMany({ with: ... })`)
  - Transactions, nested savepoints, upserts (`onConflictDoUpdate`), prepared statements, typed params (`uuid`, `pgEnum`, `numeric`, `jsonb`, `text[]`, `timestamptz`)
  - Reactive live queries via `@kvist/live`'s `drizzleAdapter`
- **Kysely** ([`test/kysely.test.ts`](./test/kysely.test.ts)):
  - `Migrator` (`migrateToLatest`, idempotency, `migrateDown`)
  - Joins, `GROUP BY` / `HAVING`, CTEs (`with`), and recursive CTEs (`withRecursive`)
  - `jsonArrayFrom` and `jsonObjectFrom` helpers (`kysely/helpers/postgres`)
  - Parameterized `= ANY($1)` predicates
  - `surviveLostConnections` recovery when a branch is deleted while pooled connections are open
- **Prisma (`@prisma/adapter-pg`)** ([`test/prisma.test.ts`](./test/prisma.test.ts)):
  - Exercises Prisma's official `PrismaPg` driver adapter (`executeScript`, `executeRaw`, `queryRaw`, `startTransaction` with `READ COMMITTED` / `REPEATABLE READ`), PostgreSQL OID-to-Prisma `ColumnType` mapping, `_prisma_migrations`, advisory lock `72707369`, and `information_schema` introspection.
  - Note: We intentionally test `@prisma/adapter-pg` directly rather than installing the `prisma` CLI (`@prisma/engines`) so CI stays fast and free of native binary downloads.
- **postgres.js** ([`test/postgres-js.test.ts`](./test/postgres-js.test.ts)):
  - Named prepared statements, parameter and result types, `describe()`, cursors, pipelining, transactions, and savepoints
  - Error fields (`schema_name`, `table_name`, `column_name`, `constraint_name`, `detail`)
  - Sequences, streaming CSV `COPY`, `ALTER TYPE ... ADD VALUE`, and generated columns
  - Set `COMPAT_POSTGRES_URL` to run the same tests against an empty PostgreSQL 18 database
- **Rust `sqlx::migrate!` + `sqlx::PgPool`** (`crates/kvist-db/tests/sqlx_orm_compat.rs`):
  - Runs `sqlx::migrate!` (advisory lock migrations + `_sqlx_migrations`), prepared statements, `Decimal`, `JSONB`, arrays, `UUID`, `TIMESTAMPTZ`, and transactions against a live `kvistdb` binary with per-branch passwords.

## Running

```bash
# TypeScript SDK + Drizzle / Kysely / Prisma / postgres.js compatibility suites
just test-sdk

# Rust sqlx::migrate! + sqlx::PgPool compatibility suite
cargo test -p kvist-db --test sqlx_orm_compat

# Everything (Rust workspace + web + SDK + all ORM suites)
just verify
```
