import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { and, asc, desc, eq, ilike, inArray, relations, sql } from "drizzle-orm";
import { drizzle } from "drizzle-orm/node-postgres";
import { migrate } from "drizzle-orm/node-postgres/migrator";
import {
  boolean,
  index,
  integer,
  jsonb,
  numeric,
  pgEnum,
  pgTable,
  serial,
  text,
  timestamp,
  uniqueIndex,
  uuid,
} from "drizzle-orm/pg-core";
import { generateDrizzleJson, generateMigration, pushSchema } from "drizzle-kit/api";
import { Pool } from "pg";
import { createKvistLive, drizzleAdapter, surviveLostConnections } from "@kvist/live";
import { startLiveKvistServer, type LiveKvistServer } from "./harness";

// --- Schema v1 ---
const roleEnum = pgEnum("user_role", ["admin", "member", "guest"]);

const users = pgTable(
  "users",
  {
    id: serial("id").primaryKey(),
    externalId: uuid("external_id").notNull(),
    email: text("email").notNull(),
    name: text("name").notNull(),
    role: roleEnum("role").notNull().default("member"),
    active: boolean("active").notNull().default(true),
    balance: numeric("balance", { precision: 12, scale: 2 }).notNull().default("0.00"),
    tags: text("tags").array().notNull(),
    meta: jsonb("meta").$type<{ tier: string; flags?: string[] }>().notNull(),
    createdAt: timestamp("created_at", { withTimezone: true }).notNull().defaultNow(),
  },
  (t) => [uniqueIndex("idx_users_email").on(t.email)],
);

const posts = pgTable(
  "posts",
  {
    id: serial("id").primaryKey(),
    authorId: integer("author_id")
      .notNull()
      .references(() => users.id, { onDelete: "cascade" }),
    title: text("title").notNull(),
    body: text("body").notNull(),
    published: boolean("published").notNull().default(false),
    views: integer("views").notNull().default(0),
  },
  (t) => [index("idx_posts_author").on(t.authorId)],
);

const comments = pgTable(
  "comments",
  {
    id: serial("id").primaryKey(),
    postId: integer("post_id")
      .notNull()
      .references(() => posts.id, { onDelete: "cascade" }),
    authorId: integer("author_id")
      .notNull()
      .references(() => users.id, { onDelete: "cascade" }),
    content: text("content").notNull(),
  },
  (t) => [index("idx_comments_post").on(t.postId)],
);

const usersRelations = relations(users, ({ many }) => ({
  posts: many(posts),
  comments: many(comments),
}));

const postsRelations = relations(posts, ({ one, many }) => ({
  author: one(users, { fields: [posts.authorId], references: [users.id] }),
  comments: many(comments),
}));

const commentsRelations = relations(comments, ({ one }) => ({
  post: one(posts, { fields: [comments.postId], references: [posts.id] }),
  author: one(users, { fields: [comments.authorId], references: [users.id] }),
}));

const schemaV1 = {
  roleEnum,
  users,
  posts,
  comments,
  usersRelations,
  postsRelations,
  commentsRelations,
};

// --- Schema v2 (adds a column to verify incremental Drizzle Kit push/diff) ---
const postsV2 = pgTable(
  "posts",
  {
    id: serial("id").primaryKey(),
    authorId: integer("author_id")
      .notNull()
      .references(() => users.id, { onDelete: "cascade" }),
    title: text("title").notNull(),
    body: text("body").notNull(),
    published: boolean("published").notNull().default(false),
    views: integer("views").notNull().default(0),
    pinned: boolean("pinned").notNull().default(false),
  },
  (t) => [index("idx_posts_author").on(t.authorId)],
);

const schemaV2 = {
  roleEnum,
  users,
  posts: postsV2,
  comments,
  usersRelations,
  postsRelations,
  commentsRelations,
};

describe("Drizzle ORM + Drizzle Kit compatibility against live kvistdb", () => {
  let srv: LiveKvistServer;

  beforeAll(async () => {
    srv = await startLiveKvistServer("kvist-drizzle-");
  }, 30_000);

  afterAll(async () => {
    await srv?.stop();
  });

  it("runs Drizzle Kit schema push, incremental push, relational queries, transactions, typed params & drizzleAdapter", async () => {
    const branchUrl = await srv.createBranch("drizzle_push");
    const pool = surviveLostConnections(new Pool({ connectionString: branchUrl, max: 6 }));
    const pushDb = drizzle(pool);
    const db = drizzle(pool, { schema: schemaV1 });

    try {
      // 1. Drizzle Kit live schema push (introspects pg_catalog + applies generated DDL)
      const push1 = await pushSchema(schemaV1, pushDb);
      expect(push1.statementsToExecute.length).toBeGreaterThan(0);
      await push1.apply();

      // Re-pushing identical schema should be a clean no-op (proves introspection parity!)
      const pushNoOp = await pushSchema(schemaV1, pushDb);
      expect(pushNoOp.statementsToExecute).toEqual([]);

      // Incremental push adding a column (`posts.pinned`)
      const push2 = await pushSchema(schemaV2, pushDb);
      expect(push2.statementsToExecute.some((s) => s.toLowerCase().includes("pinned"))).toBe(true);
      await push2.apply();

      const push2NoOp = await pushSchema(schemaV2, pushDb);
      expect(push2NoOp.statementsToExecute).toEqual([]);

      // Verify `postsV2.pinned` column works end-to-end after incremental push
      const dbV2 = drizzle(pool, { schema: schemaV2 });

      // 2. Typed inserts with UUID, enum, numeric, arrays, jsonb & RETURNING
      const aliceUuid = "11111111-1111-4111-8111-111111111111";
      const bobUuid = "22222222-2222-4222-8222-222222222222";

      const [alice, bob] = await db
        .insert(users)
        .values([
          {
            externalId: aliceUuid,
            email: "alice@kvist.dev",
            name: "Alice",
            role: "admin",
            balance: "1234.56",
            tags: ["rust", "postgres"],
            meta: { tier: "pro", flags: ["beta", "fast"] },
          },
          {
            externalId: bobUuid,
            email: "bob@kvist.dev",
            name: "Bob",
            role: "member",
            balance: "50.00",
            tags: ["ts"],
            meta: { tier: "free" },
          },
        ])
        .returning();

      expect(alice.externalId).toBe(aliceUuid);
      expect(alice.role).toBe("admin");
      expect(alice.balance).toBe("1234.56");
      expect(alice.tags).toEqual(["rust", "postgres"]);
      expect(alice.meta).toEqual({ tier: "pro", flags: ["beta", "fast"] });
      expect(alice.createdAt).toBeInstanceOf(Date);

      // Upsert (ON CONFLICT DO UPDATE)
      const [upsertedBob] = await db
        .insert(users)
        .values({
          externalId: bobUuid,
          email: "bob@kvist.dev",
          name: "Bobby",
          role: "member",
          balance: "75.25",
          tags: ["ts", "drizzle"],
          meta: { tier: "starter" },
        })
        .onConflictDoUpdate({
          target: users.email,
          set: { name: "Bobby", balance: "75.25", tags: ["ts", "drizzle"] },
        })
        .returning();
      expect(upsertedBob.id).toBe(bob.id);
      expect(upsertedBob.name).toBe("Bobby");
      expect(upsertedBob.balance).toBe("75.25");

      const [p1, p2] = await dbV2
        .insert(postsV2)
        .values([
          {
            authorId: alice.id,
            title: "Branching Postgres",
            body: "CoW branches",
            published: true,
            views: 42,
            pinned: true,
          },
          { authorId: alice.id, title: "Draft Notes", body: "WIP", published: false, views: 3 },
        ])
        .returning();
      expect(p1.pinned).toBe(true);
      expect(p2.pinned).toBe(false);

      await db.insert(comments).values([
        { postId: p1.id, authorId: bob.id, content: "Great post!" },
        { postId: p1.id, authorId: alice.id, content: "Thanks Bob!" },
      ]);

      // 3. Drizzle Relational Queries (LATERAL + json_agg + nested relations)
      const foundUsers = await db.query.users.findMany({
        orderBy: [asc(users.id)],
        with: {
          posts: {
            where: eq(posts.published, true),
            orderBy: [desc(posts.views)],
            with: {
              comments: {
                orderBy: [asc(comments.id)],
                with: {
                  author: {
                    columns: { name: true, role: true },
                  },
                },
              },
            },
          },
        },
      });

      expect(foundUsers).toHaveLength(2);
      expect(foundUsers[0].name).toBe("Alice");
      expect(foundUsers[0].posts).toHaveLength(1);
      expect(foundUsers[0].posts[0].title).toBe("Branching Postgres");
      expect(foundUsers[0].posts[0].comments).toHaveLength(2);
      expect(foundUsers[0].posts[0].comments[0].author).toEqual({ name: "Bobby", role: "member" });
      expect(foundUsers[1].posts).toEqual([]);

      // 4. Typed params, filters (`inArray`, `ilike`, `and`), and prepared statements
      const filtered = await db
        .select({ id: users.id, email: users.email, balance: users.balance })
        .from(users)
        .where(and(inArray(users.role, ["admin", "member"]), ilike(users.email, "%@KVIST.DEV")))
        .orderBy(asc(users.id));
      expect(filtered).toHaveLength(2);

      const findByEmail = db
        .select({ id: users.id, name: users.name, balance: users.balance })
        .from(users)
        .where(eq(users.email, sql.placeholder("email")))
        .prepare("find_user_by_email");

      const prepAlice = await findByEmail.execute({ email: "alice@kvist.dev" });
      const prepBob = await findByEmail.execute({ email: "bob@kvist.dev" });
      expect(prepAlice).toEqual([{ id: alice.id, name: "Alice", balance: "1234.56" }]);
      expect(prepBob).toEqual([{ id: bob.id, name: "Bobby", balance: "75.25" }]);

      // 5. Transactions: commit, rollback, and nested savepoint rollback
      await db.transaction(async (tx) => {
        await tx
          .update(users)
          .set({ balance: "1200.00" })
          .where(eq(users.id, alice.id));

        // Nested savepoint rolls back inner write while keeping outer write
        await expect(
          tx.transaction(async (sp) => {
            await sp
              .update(users)
              .set({ balance: "0.00" })
              .where(eq(users.id, alice.id));
            throw new Error("abort savepoint");
          }),
        ).rejects.toThrow("abort savepoint");

        await tx
          .update(users)
          .set({ balance: "109.81" })
          .where(eq(users.id, bob.id));
      });

      const afterTx = await db
        .select({ id: users.id, balance: users.balance })
        .from(users)
        .orderBy(asc(users.id));
      expect(afterTx).toEqual([
        { id: alice.id, balance: "1200.00" },
        { id: bob.id, balance: "109.81" },
      ]);

      // Full transaction rollback
      await expect(
        db.transaction(async (tx) => {
          await tx.delete(posts).where(eq(posts.id, p2.id));
          throw new Error("rollback tx");
        }),
      ).rejects.toThrow("rollback tx");
      const postCount = await db.select({ c: sql<number>`count(*)::int` }).from(posts);
      expect(postCount[0].c).toBe(2);

      // 6. Real `drizzleAdapter` with `@kvist/live` reactive query
      const buildRaw = (sqlText: string, params: unknown[]) => {
        const parts = sqlText.split(/\$\d+/);
        const chunks: ReturnType<typeof sql>[] = [];
        for (let i = 0; i < parts.length; i++) {
          chunks.push(sql.raw(parts[i]!));
          if (i < params.length) chunks.push(sql`${params[i]}`);
        }
        return sql.join(chunks, sql.raw(""));
      };

      const live = createKvistLive({
        runner: drizzleAdapter(db, buildRaw),
        connectionString: branchUrl,
        defaultBranch: "drizzle_push",
      });
      live.defineQuery("posts.publishedCount", async ({ trx }) => {
        const rows = await trx
          .select({ id: posts.id })
          .from(posts)
          .where(eq(posts.published, true));
        return rows.length;
      });
      await live.start();
      const seen: number[] = [];
      let sub: Awaited<ReturnType<typeof live.subscribe>> | undefined;
      try {
        sub = await live.subscribe({
          subscriber: {
            id: "drz_sub",
            sendBatch: (b) => {
              const val = b.patches[0]?.data;
              if (typeof val === "number") seen.push(val);
            },
          },
          subKey: "pub_cnt",
          queryName: "posts.publishedCount",
          input: null,
          auth: null,
        });
        expect(sub.patch.data).toBe(1);

        await live.mutate(async (trx) => {
          await trx.update(posts).set({ published: true }).where(eq(posts.id, p2.id));
        });
        const deadline = Date.now() + 5_000;
        while (seen.at(-1) !== 2 && Date.now() < deadline) {
          await Bun.sleep(20);
        }
        expect(seen.at(-1)).toBe(2);
      } finally {
        await sub?.unsubscribe();
        await live.close();
      }

      // 7. Per-branch password isolation: `main` must NOT see Drizzle tables (SQLSTATE 42P01)!
      const mainPool = new Pool({ connectionString: srv.mainUrl, max: 2 });
      try {
        const err = await mainPool.query("SELECT * FROM users").then(
          () => null,
          (e) => e as { code?: string },
        );
        expect(err?.code).toBe("42P01");
      } finally {
        await mainPool.end();
      }
    } finally {
      await pool.end();
    }
  }, 30_000);

  it("runs Drizzle Kit generated SQL migrations through drizzle-orm migrator (`__drizzle_migrations`)", async () => {
    const branchUrl = await srv.createBranch("drizzle_migrate");
    const migDir = mkdtempSync(join(tmpdir(), "kvist-drizzle-mig-"));
    const pool = surviveLostConnections(new Pool({ connectionString: branchUrl, max: 4 }));
    const db = drizzle(pool, { schema: schemaV1 });

    try {
      // Generate real SQL migration statements via Drizzle Kit API
      const emptySnap = generateDrizzleJson({});
      const snap1 = generateDrizzleJson(schemaV1, emptySnap.id);
      const stmts1 = await generateMigration(emptySnap, snap1);
      expect(stmts1.length).toBeGreaterThan(0);

      const snap2 = generateDrizzleJson(schemaV2, snap1.id);
      const stmts2 = await generateMigration(snap1, snap2);
      expect(stmts2.length).toBeGreaterThan(0);

      mkdirSync(join(migDir, "meta"), { recursive: true });
      writeFileSync(join(migDir, "0000_init.sql"), stmts1.join("\n--> statement-breakpoint\n"));
      writeFileSync(join(migDir, "0001_add_pinned.sql"), stmts2.join("\n--> statement-breakpoint\n"));
      writeFileSync(
        join(migDir, "meta", "_journal.json"),
        JSON.stringify({
          version: "7",
          dialect: "postgresql",
          entries: [
            { idx: 0, version: "7", when: 1700000000000, tag: "0000_init", breakpoints: true },
            { idx: 1, version: "7", when: 1700000001000, tag: "0001_add_pinned", breakpoints: true },
          ],
        }),
      );

      // Run Drizzle's official migrator twice (second run must be idempotent)
      await migrate(db, { migrationsFolder: migDir });
      await migrate(db, { migrationsFolder: migDir });

      const applied = await pool.query('SELECT id, hash FROM "drizzle"."__drizzle_migrations" ORDER BY id');
      expect(applied.rows).toHaveLength(2);

      // Verify migrated schema accepts data including `pinned` from migration #2
      const [u] = await db
        .insert(users)
        .values({
          externalId: "33333333-3333-4333-8333-333333333333",
          email: "mig@kvist.dev",
          name: "Migrated",
          tags: ["v2"],
          meta: { tier: "pro" },
        })
        .returning();
      const [p] = await db
        .insert(postsV2)
        .values({ authorId: u.id, title: "Hello", body: "World", pinned: true })
        .returning();
      expect(p.pinned).toBe(true);
    } finally {
      await pool.end();
      rmSync(migDir, { recursive: true, force: true });
    }
  }, 30_000);
});
