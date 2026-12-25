import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import {
  type Generated,
  Kysely,
  type Migration,
  type MigrationProvider,
  Migrator,
  PostgresDialect,
  sql,
} from "kysely";
import { jsonArrayFrom, jsonObjectFrom } from "kysely/helpers/postgres";
import { Pool } from "pg";
import { surviveLostConnections } from "@kvist/live";
import { startLiveKvistServer, type LiveKvistServer } from "./harness";

interface Database {
  orgs: {
    id: Generated<number>;
    slug: string;
    name: string;
  };
  members: {
    id: Generated<number>;
    org_id: number;
    parent_id: number | null;
    name: string;
    role: string;
    tags: string[];
  };
  invoices: {
    id: Generated<number>;
    org_id: number;
    member_id: number;
    amount_cents: number;
    status: string;
  };
}

const migrations: Record<string, Migration> = {
  "001_init": {
    async up(db) {
      await db.schema
        .createTable("orgs")
        .addColumn("id", "serial", (c) => c.primaryKey())
        .addColumn("slug", "text", (c) => c.notNull().unique())
        .addColumn("name", "text", (c) => c.notNull())
        .execute();

      await db.schema
        .createTable("members")
        .addColumn("id", "serial", (c) => c.primaryKey())
        .addColumn("org_id", "integer", (c) => c.notNull().references("orgs.id").onDelete("cascade"))
        .addColumn("parent_id", "integer", (c) => c.references("members.id").onDelete("set null"))
        .addColumn("name", "text", (c) => c.notNull())
        .addColumn("role", "text", (c) => c.notNull())
        .addColumn("tags", sql`text[]`, (c) => c.notNull())
        .execute();

      await db.schema.createIndex("idx_members_org").on("members").column("org_id").execute();
    },
    async down(db) {
      await db.schema.dropTable("members").execute();
      await db.schema.dropTable("orgs").execute();
    },
  },
  "002_invoices": {
    async up(db) {
      await db.schema
        .createTable("invoices")
        .addColumn("id", "serial", (c) => c.primaryKey())
        .addColumn("org_id", "integer", (c) => c.notNull().references("orgs.id").onDelete("cascade"))
        .addColumn("member_id", "integer", (c) => c.notNull().references("members.id").onDelete("cascade"))
        .addColumn("amount_cents", "integer", (c) => c.notNull())
        .addColumn("status", "text", (c) => c.notNull().defaultTo("open"))
        .execute();

      await db.schema.createIndex("idx_invoices_org").on("invoices").column("org_id").execute();
    },
    async down(db) {
      await db.schema.dropTable("invoices").execute();
    },
  },
};

const provider: MigrationProvider = {
  async getMigrations() {
    return migrations;
  },
};

describe("Kysely compatibility against live kvistdb", () => {
  let srv: LiveKvistServer;

  beforeAll(async () => {
    srv = await startLiveKvistServer("kvist-kysely-");
  }, 30_000);

  afterAll(async () => {
    await srv?.stop();
  });

  it("runs Kysely Migrator (up/idempotent/down), joins, CTEs, recursive CTEs, jsonArrayFrom/jsonObjectFrom, and = ANY($1)", async () => {
    const branchUrl = await srv.createBranch("kysely_main");
    const pool = surviveLostConnections(new Pool({ connectionString: branchUrl, max: 6 }));
    const db = new Kysely<Database>({
      dialect: new PostgresDialect({ pool }),
    });

    try {
      // 1. Kysely Migrator: migrateToLatest + idempotent re-run
      const migrator = new Migrator({ db, provider });
      const res1 = await migrator.migrateToLatest();
      expect(res1.error).toBeUndefined();
      expect(res1.results?.map((r) => [r.migrationName, r.status])).toEqual([
        ["001_init", "Success"],
        ["002_invoices", "Success"],
      ]);

      const res2 = await migrator.migrateToLatest();
      expect(res2.error).toBeUndefined();
      expect(res2.results).toEqual([]);

      // Seed data
      const acme = await db
        .insertInto("orgs")
        .values({ slug: "acme", name: "Acme Corp" })
        .returningAll()
        .executeTakeFirstOrThrow();
      const beta = await db
        .insertInto("orgs")
        .values({ slug: "beta", name: "Beta Labs" })
        .returningAll()
        .executeTakeFirstOrThrow();

      const ceo = await db
        .insertInto("members")
        .values({ org_id: acme.id, parent_id: null, name: "Alice", role: "ceo", tags: ["exec", "founder"] })
        .returningAll()
        .executeTakeFirstOrThrow();
      const vp = await db
        .insertInto("members")
        .values({ org_id: acme.id, parent_id: ceo.id, name: "Bob", role: "vp", tags: ["eng"] })
        .returningAll()
        .executeTakeFirstOrThrow();
      const eng = await db
        .insertInto("members")
        .values({ org_id: acme.id, parent_id: vp.id, name: "Carol", role: "eng", tags: ["eng", "db"] })
        .returningAll()
        .executeTakeFirstOrThrow();
      const betaLead = await db
        .insertInto("members")
        .values({ org_id: beta.id, parent_id: null, name: "Dave", role: "lead", tags: ["ops"] })
        .returningAll()
        .executeTakeFirstOrThrow();

      await db
        .insertInto("invoices")
        .values([
          { org_id: acme.id, member_id: vp.id, amount_cents: 15000, status: "paid" },
          { org_id: acme.id, member_id: eng.id, amount_cents: 5000, status: "open" },
          { org_id: acme.id, member_id: eng.id, amount_cents: 2500, status: "paid" },
          { org_id: beta.id, member_id: betaLead.id, amount_cents: 9900, status: "open" },
        ])
        .execute();

      // 2. Joins + GROUP BY + HAVING
      const orgTotals = await db
        .selectFrom("orgs")
        .leftJoin("invoices", "invoices.org_id", "orgs.id")
        .select([
          "orgs.slug",
          sql<number>`COALESCE(SUM(invoices.amount_cents), 0)::int`.as("total_cents"),
          sql<number>`COUNT(invoices.id)::int`.as("invoice_count"),
        ])
        .groupBy(["orgs.id", "orgs.slug"])
        .having(sql<boolean>`COALESCE(SUM(invoices.amount_cents), 0) > 5000`)
        .orderBy("orgs.slug", "asc")
        .execute();

      expect(orgTotals).toEqual([
        { slug: "acme", total_cents: 22500, invoice_count: 3 },
        { slug: "beta", total_cents: 9900, invoice_count: 1 },
      ]);

      // 3. Regular CTE (`WITH`)
      const paidSummary = await db
        .with("paid_invoices", (qb) =>
          qb
            .selectFrom("invoices")
            .select(["member_id", sql<number>`SUM(amount_cents)::int`.as("paid_cents")])
            .where("status", "=", "paid")
            .groupBy("member_id"),
        )
        .selectFrom("members")
        .innerJoin("paid_invoices", "paid_invoices.member_id", "members.id")
        .select(["members.name", "paid_invoices.paid_cents"])
        .orderBy("paid_invoices.paid_cents", "desc")
        .execute();

      expect(paidSummary).toEqual([
        { name: "Bob", paid_cents: 15000 },
        { name: "Carol", paid_cents: 2500 },
      ]);

      // 4. Recursive CTE (`WITH RECURSIVE` org hierarchy)
      const tree = await db
        .withRecursive("hierarchy", (qb) =>
          qb
            .selectFrom("members")
            .select(["id", "name", "parent_id", sql<number>`0::int`.as("depth")])
            .where("org_id", "=", acme.id)
            .where("parent_id", "is", null)
            .unionAll((ub) =>
              ub
                .selectFrom("members as m")
                .innerJoin("hierarchy as h", "h.id", "m.parent_id")
                .select(["m.id", "m.name", "m.parent_id", sql<number>`(h.depth + 1)::int`.as("depth")]),
            ),
        )
        .selectFrom("hierarchy")
        .select(["name", "depth"])
        .orderBy("depth", "asc")
        .execute();

      expect(tree).toEqual([
        { name: "Alice", depth: 0 },
        { name: "Bob", depth: 1 },
        { name: "Carol", depth: 2 },
      ]);

      // 5. `jsonArrayFrom` and `jsonObjectFrom` helpers
      const nestedOrgs = await db
        .selectFrom("orgs")
        .select((eb) => [
          "orgs.slug",
          jsonArrayFrom(
            eb
              .selectFrom("members")
              .select((meb) => [
                "members.name",
                "members.role",
                jsonObjectFrom(
                  meb
                    .selectFrom("members as mgr")
                    .select(["mgr.name", "mgr.role"])
                    .whereRef("mgr.id", "=", "members.parent_id"),
                ).as("manager"),
                jsonArrayFrom(
                  meb
                    .selectFrom("invoices")
                    .select(["invoices.amount_cents", "invoices.status"])
                    .whereRef("invoices.member_id", "=", "members.id")
                    .orderBy("invoices.amount_cents", "desc"),
                ).as("invoices"),
              ])
              .whereRef("members.org_id", "=", "orgs.id")
              .orderBy("members.id", "asc"),
          ).as("members"),
        ])
        .orderBy("orgs.slug", "asc")
        .execute();

      expect(nestedOrgs).toHaveLength(2);
      expect(nestedOrgs[0].slug).toBe("acme");
      expect(nestedOrgs[0].members).toEqual([
        { name: "Alice", role: "ceo", manager: null, invoices: [] },
        {
          name: "Bob",
          role: "vp",
          manager: { name: "Alice", role: "ceo" },
          invoices: [{ amount_cents: 15000, status: "paid" }],
        },
        {
          name: "Carol",
          role: "eng",
          manager: { name: "Bob", role: "vp" },
          invoices: [
            { amount_cents: 5000, status: "open" },
            { amount_cents: 2500, status: "paid" },
          ],
        },
      ]);
      expect(nestedOrgs[1].slug).toBe("beta");
      expect(nestedOrgs[1].members).toEqual([
        {
          name: "Dave",
          role: "lead",
          manager: null,
          invoices: [{ amount_cents: 9900, status: "open" }],
        },
      ]);

      // 6. `= ANY($1)` parameterized array predicates
      const targetIds = [ceo.id, eng.id];
      const byIds = await db
        .selectFrom("members")
        .select(["id", "name"])
        .where(sql<boolean>`id = ANY(${targetIds}::int[])`)
        .orderBy("id", "asc")
        .execute();
      expect(byIds).toEqual([
        { id: ceo.id, name: "Alice" },
        { id: eng.id, name: "Carol" },
      ]);

      const byTag = await db
        .selectFrom("members")
        .select(["name"])
        .where(sql<boolean>`${"eng"} = ANY(tags)`)
        .orderBy("name", "asc")
        .execute();
      expect(byTag).toEqual([{ name: "Bob" }, { name: "Carol" }]);

      // 7. `migrateDown` rolls back the latest migration cleanly
      const downRes = await migrator.migrateDown();
      expect(downRes.error).toBeUndefined();
      expect(downRes.results?.map((r) => [r.migrationName, r.status])).toEqual([
        ["002_invoices", "Success"],
      ]);
      const downErr = await db
        .selectFrom("invoices")
        .selectAll()
        .execute()
        .then(
          () => null,
          (e) => e as { code?: string },
        );
      expect(downErr?.code).toBe("42P01");
    } finally {
      await db.destroy();
    }
  }, 30_000);

  it("survives server-terminated connections when a branch is deleted (`surviveLostConnections`)", async () => {
    const ephemeralUrl = await srv.createBranch("kysely_ephemeral");
    const pool = surviveLostConnections(new Pool({ connectionString: ephemeralUrl, max: 3 }));
    const db = new Kysely<{ kv: { id: number; val: string } }>({
      dialect: new PostgresDialect({ pool }),
    });

    const unhandled: unknown[] = [];
    const onUncaught = (err: unknown) => unhandled.push(err);
    process.on("uncaughtException", onUncaught);

    try {
      await sql`CREATE TABLE kv (id INT PRIMARY KEY, val TEXT NOT NULL)`.execute(db);
      await db.insertInto("kv").values({ id: 1, val: "alive" }).execute();
      const before = await db.selectFrom("kv").selectAll().executeTakeFirstOrThrow();
      expect(before.val).toBe("alive");

      // Delete the branch while the pool has an idle open connection:
      // kvistdb closes the socket with 57P01; surviveLostConnections prevents Node/Bun from crashing!
      await srv.branches.delete("kysely_ephemeral");
      await Bun.sleep(100);

      // Next query against the deleted branch fails cleanly with auth/admin-disconnect error (no crash)
      const delErr = await db
        .selectFrom("kv")
        .selectAll()
        .execute()
        .then(
          () => null,
          (e) => e as { code?: string },
        );
      expect(["28P01", "57P01", "3D000"]).toContain(delErr?.code ?? "");
      expect(unhandled).toEqual([]);

      // Recreating the branch gives a new password and a fresh pool connects cleanly
      const freshUrl = await srv.createBranch("kysely_ephemeral");
      expect(freshUrl).not.toBe(ephemeralUrl);
      const freshPool = surviveLostConnections(new Pool({ connectionString: freshUrl, max: 2 }));
      const freshDb = new Kysely<{ kv: { id: number } }>({
        dialect: new PostgresDialect({ pool: freshPool }),
      });
      try {
        const res = await sql<{ ok: number }>`SELECT 1 AS ok`.execute(freshDb);
        expect(Number(res.rows[0]?.ok)).toBe(1);
      } finally {
        await freshDb.destroy();
      }
      await srv.branches.delete("kysely_ephemeral");
    } finally {
      process.off("uncaughtException", onUncaught);
      await db.destroy();
    }
  }, 20_000);
});
