import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import { PrismaPg } from "@prisma/adapter-pg";
import { ColumnTypeEnum } from "@prisma/driver-adapter-utils";
import { Pool } from "pg";
import { surviveLostConnections } from "@kvist/live";
import { startLiveKvistServer, type LiveKvistServer } from "./harness";

/**
 * Prisma compatibility tests using Prisma's official `@prisma/adapter-pg` driver adapter
 * against a live `kvistdb` server (with per-branch passwords).
 *
 * We intentionally use `@prisma/adapter-pg` directly rather than the `prisma` CLI package
 * (`@prisma/engines`) so CI does not depend on native engine binary downloads.
 * This exercises Prisma's exact `SqlDriverAdapter` protocol:
 * - `executeScript`, `executeRaw`, `queryRaw`, `startTransaction` (with isolation levels)
 * - PostgreSQL OID -> Prisma `ColumnType` mapping (Int32, Int64, Numeric, Text, Boolean, Json, Uuid, DateTime, Bytes, Arrays)
 * - Prisma Migrate's `_prisma_migrations` table, advisory lock (`72707369`), and `information_schema` / `pg_catalog` introspection queries
 */
describe("Prisma (@prisma/adapter-pg) compatibility against live kvistdb", () => {
  let srv: LiveKvistServer;

  beforeAll(async () => {
    srv = await startLiveKvistServer("kvist-prisma-");
  }, 30_000);

  afterAll(async () => {
    await srv?.stop();
  });

  it("supports PrismaPg queries, OID type mapping, transactions, and Prisma Migrate SQL protocol", async () => {
    const branchUrl = await srv.createBranch("prisma_compat");
    // Use a 1-connection migration pool so session-level pg_try_advisory_lock/unlock stay pinned to one backend.
    const migPool = surviveLostConnections(new Pool({ connectionString: branchUrl, max: 1 }));
    const migAdapter = await new PrismaPg(migPool, { disposeExternalPool: false }).connect();

    const pool = surviveLostConnections(new Pool({ connectionString: branchUrl, max: 6 }));
    const factory = new PrismaPg(pool, { disposeExternalPool: false });
    const adapter = await factory.connect();

    try {
      // 1. Prisma Migrate advisory lock (72707369 = 'p''r''i''s' lock ID used by Prisma Migrate)
      const lockRes = await migAdapter.queryRaw({
        sql: "SELECT pg_try_advisory_lock($1) AS locked",
        args: [72707369],
        argTypes: [{ arity: "scalar", scalarType: "int" }],
      });
      expect(lockRes.rows).toEqual([[true]]);
      expect(lockRes.columnTypes).toEqual([ColumnTypeEnum.Boolean]);

      // 2. Prisma Migrate `_prisma_migrations` + application schema via `executeScript`
      await migAdapter.executeScript(`
        CREATE TABLE "_prisma_migrations" (
          "id" VARCHAR(36) PRIMARY KEY NOT NULL,
          "checksum" VARCHAR(64) NOT NULL,
          "finished_at" TIMESTAMPTZ,
          "migration_name" VARCHAR(255) NOT NULL,
          "logs" TEXT,
          "rolled_back_at" TIMESTAMPTZ,
          "started_at" TIMESTAMPTZ NOT NULL DEFAULT now(),
          "applied_steps_count" INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE "Product" (
          "id" SERIAL PRIMARY KEY,
          "bigSeq" BIGINT NOT NULL,
          "sku" UUID NOT NULL UNIQUE,
          "name" TEXT NOT NULL,
          "price" NUMERIC(12, 2) NOT NULL,
          "inStock" BOOLEAN NOT NULL DEFAULT true,
          "tags" TEXT[] NOT NULL,
          "metadata" JSONB NOT NULL,
          "payload" BYTEA,
          "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now()
        );
      `);

      const insertedMig = await migAdapter.executeRaw({
        sql: `INSERT INTO "_prisma_migrations" ("id", "checksum", "finished_at", "migration_name", "applied_steps_count")
              VALUES ($1, $2, now(), $3, $4)`,
        args: ["mig-0001", "deadbeef".repeat(8), "20260101000000_init", 2],
        argTypes: [
          { arity: "scalar", scalarType: "string" },
          { arity: "scalar", scalarType: "string" },
          { arity: "scalar", scalarType: "string" },
          { arity: "scalar", scalarType: "int" },
        ],
      });
      expect(insertedMig).toBe(1);

      const unlockRes = await migAdapter.queryRaw({
        sql: "SELECT pg_advisory_unlock($1) AS unlocked",
        args: [72707369],
        argTypes: [{ arity: "scalar", scalarType: "int" }],
      });
      expect(unlockRes.rows).toEqual([[true]]);

      // 3. Prisma `queryRaw` + `executeRaw` with full PostgreSQL OID -> Prisma ColumnType mapping
      const sku1 = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
      const inserted = await adapter.queryRaw({
        sql: `INSERT INTO "Product" ("bigSeq", "sku", "name", "price", "inStock", "tags", "metadata", "payload")
              VALUES ($1::bigint, $2::uuid, $3, $4::numeric, $5, $6::text[], $7::jsonb, $8)
              RETURNING "id", "bigSeq", "sku", "name", "price", "inStock", "tags", "metadata", "payload", "createdAt"`,
        args: [
          "9007199254740993",
          sku1,
          "Kvist Pro",
          "199.95",
          true,
          ["database", "postgres"],
          JSON.stringify({ cores: 8, cow: true }),
          Buffer.from([0xde, 0xad, 0xbe, 0xef]),
        ],
        argTypes: [
          { arity: "scalar", scalarType: "bigint" },
          { arity: "scalar", scalarType: "uuid" },
          { arity: "scalar", scalarType: "string" },
          { arity: "scalar", scalarType: "decimal" },
          { arity: "scalar", scalarType: "boolean" },
          { arity: "list", scalarType: "string" },
          { arity: "scalar", scalarType: "json" },
          { arity: "scalar", scalarType: "bytes" },
        ],
      });

      expect(inserted.columnNames).toEqual([
        "id",
        "bigSeq",
        "sku",
        "name",
        "price",
        "inStock",
        "tags",
        "metadata",
        "payload",
        "createdAt",
      ]);
      expect(inserted.columnTypes).toEqual([
        ColumnTypeEnum.Int32,
        ColumnTypeEnum.Int64,
        ColumnTypeEnum.Uuid,
        ColumnTypeEnum.Text,
        ColumnTypeEnum.Numeric,
        ColumnTypeEnum.Boolean,
        ColumnTypeEnum.TextArray,
        ColumnTypeEnum.Json,
        ColumnTypeEnum.Bytes,
        ColumnTypeEnum.DateTime,
      ]);
      expect(inserted.rows).toHaveLength(1);
      const row = inserted.rows[0]!;
      expect(row[0]).toBe(1);
      expect(row[1]).toBe("9007199254740993");
      expect(row[2]).toBe(sku1);
      expect(row[3]).toBe("Kvist Pro");
      expect(row[4]).toBe("199.95");
      expect(row[5]).toBe(true);
      expect(row[6]).toEqual(["database", "postgres"]);
      // Prisma's SqlDriverAdapter contract returns JSON/JSONB columns as serialized strings.
      expect(JSON.parse(row[7] as string)).toEqual({ cores: 8, cow: true });
      expect(Buffer.from(row[8] as Uint8Array)).toEqual(Buffer.from([0xde, 0xad, 0xbe, 0xef]));
      expect(Number.isNaN(Date.parse(row[9] as string))).toBe(false);

      // 4. Interactive transactions via `startTransaction` (commit + rollback)
      // Note: `@prisma/adapter-pg` sets `usePhantomQuery: false`, so callers issue SQL
      // COMMIT/ROLLBACK before calling `tx.commit()`/`tx.rollback()` to release the client.
      const txCommit = await adapter.startTransaction("READ COMMITTED");
      try {
        await txCommit.executeRaw({
          sql: `UPDATE "Product" SET "price" = $1::numeric WHERE "id" = $2`,
          args: ["249.00", 1],
          argTypes: [
            { arity: "scalar", scalarType: "decimal" },
            { arity: "scalar", scalarType: "int" },
          ],
        });
        await txCommit.executeRaw({ sql: "COMMIT", args: [], argTypes: [] });
        await txCommit.commit();
      } catch (err) {
        await txCommit.executeRaw({ sql: "ROLLBACK", args: [], argTypes: [] });
        await txCommit.rollback();
        throw err;
      }

      const txRollback = await adapter.startTransaction("REPEATABLE READ");
      try {
        await txRollback.executeRaw({
          sql: `UPDATE "Product" SET "price" = $1::numeric WHERE "id" = $2`,
          args: ["1.00", 1],
          argTypes: [
            { arity: "scalar", scalarType: "decimal" },
            { arity: "scalar", scalarType: "int" },
          ],
        });
      } finally {
        await txRollback.executeRaw({ sql: "ROLLBACK", args: [], argTypes: [] });
        await txRollback.rollback();
      }

      const afterTx = await adapter.queryRaw({
        sql: `SELECT "price" FROM "Product" WHERE "id" = $1`,
        args: [1],
        argTypes: [{ arity: "scalar", scalarType: "int" }],
      });
      expect(afterTx.rows).toEqual([["249.00"]]);

      // 5. Prisma-style `information_schema` & `pg_catalog` introspection
      const introspected = await adapter.queryRaw({
        sql: `SELECT table_name, column_name, data_type
              FROM information_schema.columns
              WHERE table_schema = 'public' AND table_name = 'Product'
              ORDER BY ordinal_position`,
        args: [],
        argTypes: [],
      });
      expect(introspected.rows).toEqual([
        ["Product", "id", "integer"],
        ["Product", "bigSeq", "bigint"],
        ["Product", "sku", "uuid"],
        ["Product", "name", "text"],
        ["Product", "price", "numeric"],
        ["Product", "inStock", "boolean"],
        ["Product", "tags", "ARRAY"],
        ["Product", "metadata", "jsonb"],
        ["Product", "payload", "bytea"],
        ["Product", "createdAt", "timestamp with time zone"],
      ]);

      const pgCatTables = await adapter.queryRaw({
        sql: `SELECT c.relname FROM pg_catalog.pg_class c
              JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
              WHERE n.nspname = 'public' AND c.relkind = 'r'
              ORDER BY c.relname`,
        args: [],
        argTypes: [],
      });
      expect(pgCatTables.rows).toEqual([["Product"], ["_prisma_migrations"]]);
    } finally {
      await adapter.dispose();
      await migAdapter.dispose();
      await pool.end();
      await migPool.end();
    }
  }, 30_000);
});
