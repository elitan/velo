import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";
import postgres, { type PendingQuery, type PostgresError, type Row, type RowList, type Sql } from "postgres";
import { startLiveKvistServer, type LiveKvistServer } from "./harness";

/**
 * postgres.js (https://github.com/porsager/postgres) against a live `kvistdb` server.
 *
 * It differs from `pg` in that it pipelines queries on each connection, keeps named prepared
 * statements, asks for the types of parameters before it sends them, and streams `COPY`.
 *
 * Set `COMPAT_POSTGRES_URL` to run the same tests against an empty PostgreSQL 18 database.
 */
describe("postgres.js compatibility against live kvistdb", () => {
  let srv: LiveKvistServer | undefined;
  let url = process.env.COMPAT_POSTGRES_URL ?? "";
  let sql: Sql;

  const connect = (max: number) => postgres(url, { max, onnotice: () => {} });

  beforeAll(async () => {
    if (!url) {
      srv = await startLiveKvistServer("kvist-postgres-js-");
      url = await srv.createBranch("postgres_js");
    }
    sql = connect(4);
  }, 30_000);

  afterAll(async () => {
    await sql?.end({ timeout: 1 });
    await srv?.stop();
  });

  /** The error of a query that has to fail. */
  async function failure(query: PromiseLike<unknown>): Promise<PostgresError> {
    try {
      await query;
    } catch (err) {
      return err as PostgresError;
    }
    throw new Error("the query did not fail");
  }

  async function values(query: PendingQuery<Row[]>): Promise<unknown[][]> {
    return [...(await query.values())];
  }

  async function text(stream: AsyncIterable<Uint8Array>): Promise<string> {
    const chunks: Uint8Array[] = [];
    for await (const chunk of stream) chunks.push(chunk);
    return Buffer.concat(chunks).toString("utf8");
  }

  it("prepares statements and converts parameters and results", async () => {
    await sql`CREATE TABLE things (
      id INT PRIMARY KEY, name TEXT, price NUMERIC(10, 2), big BIGINT, ok BOOLEAN,
      doc JSONB, tags TEXT[], at TIMESTAMPTZ, raw BYTEA)`;
    const at = new Date("2026-02-03T04:05:06.789Z");
    const row = {
      id: 1, name: "å 'quoted'", price: "12.50", big: "9007199254740993", ok: true,
      doc: { a: [1, null] }, tags: ["x", 'y "z"', "a,b"], at, raw: Buffer.from([0, 1, 255]),
    };
    const columns = [
      "id", "name", "price", "big", "ok", "tags", "at", "raw",
    ] as const;
    await sql`INSERT INTO things ${sql(row, ...columns)}`;
    await sql`UPDATE things SET doc = ${sql.json(row.doc)} WHERE id = ${1}`;
    await sql`INSERT INTO things ${sql([{ id: 2, name: null }, { id: 3, name: "c" }])}`;

    // The same statement again and again, with and without a match.
    for (const [id, found] of [[1, 1], [2, 1], [9, 0], [1, 1]] as const) {
      const rows = await sql`SELECT * FROM things WHERE id = ${id}`;
      expect(rows.count).toBe(found);
      if (id === 1) expect({ ...rows[0], raw: Buffer.from(rows[0]!.raw) }).toEqual(row);
    }
    expect(await values(sql`SELECT id FROM things WHERE id IN ${sql([1, 3])} ORDER BY id`))
      .toEqual([[1], [3]]);
    expect(await values(sql`SELECT id FROM things WHERE id = ANY(${[2, 3]}) ORDER BY id`))
      .toEqual([[2], [3]]);

    const described = await sql`SELECT id, name FROM things WHERE big > ${1}`.describe();
    expect(described.types).toEqual([20]);
    expect(described.columns.map((c) => [c.name, c.type])).toEqual([["id", 23], ["name", 25]]);

    const sizes: number[] = [];
    await sql`SELECT generate_series(1, 25) AS n`.cursor(10, async (rows) => {
      sizes.push(rows.length);
    });
    expect(sizes).toEqual([10, 10, 5]);

    // A statement stays usable when a migration changes its table.
    const one = connect(1);
    const count = () => one`SELECT count(*)::int AS n FROM things WHERE id > ${0}`;
    expect((await count())[0]!.n).toBe(3);
    await one`ALTER TABLE things ADD COLUMN extra INT`;
    expect((await count())[0]!.n).toBe(3);
    await one.end();
  });

  it("pipelines queries and keeps the errors apart", async () => {
    await sql`CREATE TABLE hits (id INT PRIMARY KEY, n INT)`;
    const one = connect(1);
    const results = await Promise.allSettled([
      ...Array.from({ length: 50 }, (_, i) => one`INSERT INTO hits VALUES (${i}, ${i * 2})`),
      one`INSERT INTO hits VALUES (${7}, ${0})`,
      one`SELECT ${1}::int / 0`,
      one`SELECT count(*)::int AS n FROM hits`,
    ]);
    const failed = results.flatMap((r) => (r.status === "rejected" ? [r.reason.code] : []));
    expect(failed).toEqual(["23505", "22012"]);
    const last = results.at(-1) as PromiseFulfilledResult<RowList<Row[]>>;
    expect(last.value[0]!.n).toBe(50);

    // All of a pipelined transaction, or nothing.
    const [, total] = await one.begin((tx) => [
      tx`UPDATE hits SET n = n + 1 WHERE id < ${10}`,
      tx`SELECT sum(n)::int AS n FROM hits`,
    ]);
    expect(total![0]!.n).toBe(2460);
    const err = await failure(one.begin((tx) => [
      tx`DELETE FROM hits`,
      tx`INSERT INTO hits VALUES (${1}, ${1}), (${1}, ${2})`,
      tx`SELECT 1`,
    ]));
    expect(err.code).toBe("23505");
    expect((await one`SELECT count(*)::int AS n FROM hits`)[0]!.n).toBe(50);

    await one.begin(async (tx) => {
      await tx`UPDATE hits SET n = 0 WHERE id = 1`;
      const inner = tx.savepoint(async (sp) => {
        await sp`UPDATE hits SET n = -1 WHERE id = 1`;
        await sp`SELECT 1 / 0`;
      });
      expect((await failure(inner)).code).toBe("22012");
    });
    expect((await one`SELECT n FROM hits WHERE id = 1`)[0]!.n).toBe(0);
    await one.end();
  });

  it("reports what an error is about", async () => {
    await sql`CREATE SCHEMA shop`;
    await sql`CREATE TABLE shop.users (id INT PRIMARY KEY, email TEXT NOT NULL,
      age INT CONSTRAINT adult CHECK (age >= 18), CONSTRAINT one_email UNIQUE (email))`;
    await sql`CREATE TABLE shop.orders (id INT PRIMARY KEY,
      user_id INT CONSTRAINT buyer REFERENCES shop.users (id))`;
    await sql`INSERT INTO shop.users VALUES (1, ${"a@example.com"}, ${20})`;
    await sql`INSERT INTO shop.orders VALUES (1, 1)`;

    const unique = await failure(
      sql`INSERT INTO shop.users VALUES (${2}, ${"a@example.com"}, ${30})`,
    );
    expect(unique).toMatchObject({
      name: "PostgresError",
      severity: "ERROR",
      code: "23505",
      message: 'duplicate key value violates unique constraint "one_email"',
      detail: "Key (email)=(a@example.com) already exists.",
      schema_name: "shop",
      table_name: "users",
      constraint_name: "one_email",
    });
    expect(await failure(sql`INSERT INTO shop.users VALUES (${3}, ${"b"}, ${17})`)).toMatchObject({
      code: "23514",
      detail: "Failing row contains (3, b, 17).",
      schema_name: "shop",
      table_name: "users",
      constraint_name: "adult",
    });
    const missing = await failure(sql`INSERT INTO shop.users (id) VALUES (${4})`);
    expect(missing).toMatchObject({
      code: "23502",
      detail: "Failing row contains (4, null, null).",
      schema_name: "shop",
      table_name: "users",
      column_name: "email",
    });
    expect(missing.constraint_name).toBeUndefined();
    expect(await failure(sql`INSERT INTO shop.orders VALUES (${2}, ${99})`)).toMatchObject({
      code: "23503",
      detail: 'Key (user_id)=(99) is not present in table "users".',
      schema_name: "shop",
      table_name: "orders",
      constraint_name: "buyer",
    });
    expect(await failure(sql`DELETE FROM shop.users`)).toMatchObject({
      code: "23503",
      detail: 'Key (id)=(1) is still referenced from table "orders".',
      table_name: "orders",
      constraint_name: "buyer",
    });
    expect(await failure(sql`SELECT nam FROM shop.users WHERE id = ${1}`)).toMatchObject({
      code: "42703",
      message: 'column "nam" does not exist',
    });
    expect((await failure(sql`SELECT * FROM shop.nothing`)).code).toBe("42P01");
  });

  it("uses sequences", async () => {
    await sql`CREATE SEQUENCE tickets START WITH 100 INCREMENT BY 10`;
    const next = async (db: Sql) => Number((await db`SELECT nextval('tickets') AS n`)[0]!.n);
    // Each connection gets its own values, also when they are asked for at the same time.
    const seen = await Promise.all(Array.from({ length: 20 }, () => next(sql)));
    expect(seen.sort((a, b) => a - b)).toEqual(Array.from({ length: 20 }, (_, i) => 100 + i * 10));

    const one = connect(1);
    expect((await failure(one`SELECT currval('tickets')`)).code).toBe("55000");
    expect((await failure(one`SELECT lastval()`)).code).toBe("55000");
    const rolledBack = await failure(one.begin(async (tx) => {
      expect((await tx`SELECT nextval('tickets') AS n`)[0]!.n).toBe("300");
      await tx`SELECT 1 / 0`;
    }));
    expect(rolledBack.code).toBe("22012");
    expect((await one`SELECT currval('tickets') AS c, lastval() AS l`)[0]).toEqual({
      c: "300", l: "300",
    });
    expect(await next(one)).toBe(310);
    await one`SELECT setval('tickets', ${500}, false)`;
    expect(await next(one)).toBe(500);
    await one`ALTER SEQUENCE tickets RESTART WITH 7`;
    expect(await next(one)).toBe(7);

    await one`CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, body TEXT)`;
    await one`INSERT INTO notes VALUES (${41}, ${"imported"})`;
    await one`SELECT setval(pg_get_serial_sequence('notes', 'id'), max(id)) FROM notes`;
    expect((await one`INSERT INTO notes (body) VALUES (${"new"}) RETURNING id`)[0]!.id).toBe("42");
    expect(await values(one`SELECT sequence_name, increment FROM information_schema.sequences
      WHERE sequence_schema = 'public' ORDER BY 1`))
      .toEqual([["notes_id_seq", "1"], ["tickets", "10"]]);
    await one.end();
  });

  it("streams CSV with COPY", async () => {
    await sql`CREATE TABLE csv (id INT PRIMARY KEY, a TEXT, b TEXT)`;
    const tricky = [
      "id,a,b",
      '1,,""',
      '2,"say ""hi"", ok","two\nlines"',
      '3,"å,雪",plain',
      '4,"""", x ',
    ].join("\n") + "\n";
    // One byte at a time, so that quotes, line breaks and characters are split.
    const bytes = [...Buffer.from(tricky)].map((b) => Buffer.from([b]));
    await pipeline(
      Readable.from(bytes),
      await sql`COPY csv FROM STDIN WITH (FORMAT csv, HEADER true)`.writable(),
    );
    expect(await values(sql`SELECT * FROM csv ORDER BY id`)).toEqual([
      [1, null, ""],
      [2, 'say "hi", ok', "two\nlines"],
      [3, "å,雪", "plain"],
      [4, '"', " x "],
    ]);
    const out = await sql`COPY (SELECT * FROM csv ORDER BY id) TO STDOUT CSV HEADER`.readable();
    expect(await text(out)).toBe(tricky);
    const custom = await sql`COPY (SELECT id, a, b FROM csv WHERE id < 3 ORDER BY id) TO STDOUT
      (FORMAT csv, DELIMITER ';', QUOTE '''', ESCAPE '\\', NULL 'nil')`.readable();
    expect(await text(custom)).toBe("1;nil;\n2;say \"hi\", ok;'two\nlines'\n");

    // More than fits into one message.
    await sql`CREATE TABLE many (id INT PRIMARY KEY, body TEXT)`;
    const line = (i: number) => `${i},"row ""${i}"", ${"x".repeat(60)}"\n`;
    const parts = Array.from({ length: 200 }, (_, p) =>
      Array.from({ length: 50 }, (_, i) => line(p * 50 + i)).join(""));
    await pipeline(Readable.from(parts), await sql`COPY many FROM STDIN CSV`.writable());
    expect(await values(sql`SELECT count(*)::int, sum(length(body))::int,
      count(*) FILTER (WHERE body = 'row "' || id || '", ' || ${"x".repeat(60)})::int FROM many`))
      .toEqual([[10_000, 10_000 * 68 + 38_890, 10_000]]);
    // Small enough for the buffer of the stream: postgres.js may leave the connection paused when
    // the last part of a `COPY` fills it.
    const back = await sql`COPY (SELECT * FROM many WHERE id < 100 ORDER BY id) TO STDOUT CSV`
      .readable();
    expect(await text(back)).toBe(parts.slice(0, 2).join(""));

    // A bad line stores nothing, and the connection goes on. postgres.js drops the error of a
    // `COPY` and only finishes its stream with the next query, so there is no message to check.
    const one = connect(1);
    const bad = pipeline(
      Readable.from(["10,a,b\n", "oops,a,b\n"]),
      await one`COPY csv FROM STDIN CSV`.writable(),
    );
    expect((await one`SELECT count(*)::int AS n FROM csv`)[0]!.n).toBe(4);
    await bad;
    await one.end();
  });

  it("adds enum values and generated columns", async () => {
    await sql`CREATE TYPE size AS ENUM ('small', 'large')`;
    await sql`CREATE TABLE shirts (id INT PRIMARY KEY, size size, price INT, amount INT,
      total INT GENERATED ALWAYS AS (price * amount) STORED)`;
    await sql`INSERT INTO shirts (id, size, price, amount) VALUES (1, ${"large"}, ${5}, ${2})`;
    await sql`ALTER TYPE size ADD VALUE 'medium' BEFORE 'large'`;
    await sql`ALTER TYPE size ADD VALUE IF NOT EXISTS 'medium'`;
    expect((await failure(sql`ALTER TYPE size ADD VALUE 'medium'`)).code).toBe("42710");
    await sql`INSERT INTO shirts (id, size, price, amount)
      VALUES (2, ${"small"}, 1, 1), (3, ${"medium"}, 2, 2)
      ON CONFLICT (id) DO UPDATE SET amount = excluded.amount`;
    expect(await values(sql`SELECT size, total FROM shirts ORDER BY size`))
      .toEqual([["small", 1], ["medium", 4], ["large", 10]]);
    expect(await values(sql`SELECT id FROM shirts WHERE size > ${"small"} ORDER BY size DESC`))
      .toEqual([[1], [3]]);
    const label = await failure(sql`UPDATE shirts SET size = ${"huge"}`);
    expect(label.code).toBe("22P02");
    expect(label.message).toBe('invalid input value for enum size: "huge"');

    expect(await sql`UPDATE shirts SET price = ${7} WHERE id = ${1} RETURNING total`)
      .toMatchObject([{ total: 14 }]);
    expect(await sql`INSERT INTO shirts AS s (id, price, amount) VALUES (${1}, 0, ${3})
      ON CONFLICT (id) DO UPDATE SET amount = excluded.amount RETURNING total`)
      .toMatchObject([{ total: 21 }]);
    const written = await failure(sql`UPDATE shirts SET total = ${1}`);
    expect(written.code).toBe("428C9");
    expect(written.detail).toBe('Column "total" is a generated column.');
    expect(await values(sql`SELECT is_generated, generation_expression FROM information_schema.columns
      WHERE table_name = 'shirts' AND column_name = 'total'`))
      .toEqual([["ALWAYS", "(price * amount)"]]);
  });
});
