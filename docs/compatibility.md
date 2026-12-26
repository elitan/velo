# PostgreSQL compatibility

[← Back to the README](../README.md)

Kvist speaks the PostgreSQL protocol and aims for the SQL that most applications use. We compare its answers with PostgreSQL 18. To clients it reports version 17.

| Supported | Not planned |
|---|---|
| **Protocol:** simple and extended queries, pipelining, text and binary values, `COPY`, `LISTEN`/`NOTIFY`, query cancellation, SCRAM-SHA-256 and TLS | Procedures and functions in C |
| **Errors:** SQLSTATE codes with the schema, table, column, constraint, detail and hint | C extensions |
| **Types:** `SMALLINT`/`INT`/`BIGINT`, `REAL`/`DOUBLE PRECISION`, `NUMERIC`, `BOOL`, `TEXT`/`VARCHAR`/`CHAR`, `BYTEA`, `UUID`, `DATE`, `TIMESTAMP`/`TIMESTAMPTZ`, `INTERVAL`, `JSON`/`JSONB`, arrays, enums, `TSVECTOR`/`TSQUERY`, `VECTOR(N)`, `GEOMETRY`/`GEOGRAPHY` | Table inheritance, rules, XML, range types, and the geometric types that PostgreSQL has itself |
| **Tables:** `SERIAL`, identity and stored generated columns, sequences, views, schemas, primary, unique and foreign keys, `CHECK`, partial and expression indexes, `ALTER TABLE` | Two-phase commit and logical replication slots |
| **Queries:** joins, `LATERAL`, CTEs (also recursive), subqueries, window functions, `DISTINCT ON`, `ON CONFLICT`, `RETURNING`, `ILIKE`, regular expressions, `EXPLAIN` | Autovacuum settings: Kvist drops old history by itself |
| **Transactions:** `READ COMMITTED`, `REPEATABLE READ`, `SERIALIZABLE`, savepoints, row locks, advisory locks and deadlock detection | |

Kvist also has [branches](branching.md), and [time travel, vector search and BM25 ranking](sql.md).

## Migrations

These are often what stops a migration tool, and they work as in PostgreSQL:

- `CREATE TYPE ... AS ENUM`, and `ALTER TYPE ... ADD VALUE`, `RENAME VALUE` and `RENAME TO`
- `CREATE`, `ALTER` and `DROP SEQUENCE`, and `nextval`, `currval`, `setval` and `lastval`
- `GENERATED ALWAYS` or `BY DEFAULT AS IDENTITY`, and changing it with `ALTER COLUMN`
- `GENERATED ALWAYS AS (...) STORED`
- `COPY` in the text and CSV formats, with `HEADER`, `DELIMITER`, `QUOTE`, `ESCAPE` and `NULL`

See [SQL extras](sql.md#sequences-enums-and-generated-columns) for examples.

## Drivers and ORMs

CI runs these against a real `kvistdb`:

| Client | What is tested |
|---|---|
| Drizzle | `drizzle-kit` push, generated migrations, relational queries, savepoints |
| Kysely | Migrations up and down, joins, CTEs, JSON helpers |
| Prisma | The `@prisma/adapter-pg` driver adapter and its introspection queries, but not the `prisma` CLI |
| `postgres.js` | Prepared statements, cursors, pipelining, `COPY`, error fields |
| `sqlx` | `sqlx::migrate!`, connection pool, typed parameters |
| `tokio-postgres` | Most of our own tests |

`node-postgres` is what Drizzle, Kysely and Prisma connect with in these tests. `psql` works too, including `\d`, `\dt`, `\di`, `\ds`, `\dn`, `\l` and `\copy`, but not `\dT` and `\du`. [More about the test suite](../packages/orm-compat/README.md).

## Known gaps

**Statements**

- `CREATE EXTENSION` only knows what is built in: `vector`, `pg_trgm`, `pgcrypto`, `rum`, `uuid-ossp`, `postgis` and `plpgsql`. Others are an error. [What each of them has](sql.md#extensions). [`kvistdb import`](branching.md#import-a-dump-from-postgresql-or-neon) runs it, and skips the extensions that Kvist does not have.
- `CREATE PROCEDURE`, `CREATE AGGREGATE`, `CREATE DOMAIN`, `CREATE TABLE ... AS`, `SELECT ... INTO`, temporary tables, materialized views, partitions, `MERGE`, `DO`, and roles or policies in SQL are missing.
- `GRANT` and `REVOKE` are accepted but do nothing. Every connection to a branch can do everything on it.
- `PREPARE`, `EXECUTE` and `DECLARE CURSOR` are missing in SQL. Prepared statements and cursors of drivers work, as they use the protocol.
- `NATURAL JOIN`, `ROLLUP`, `CUBE`, `GROUPING SETS`, `SIMILAR TO` and `TABLESAMPLE` are missing.

**Tables and types**

- `DEFERRABLE INITIALLY DEFERRED` constraints are checked at the end of each statement, not at commit.
- `ON DELETE SET DEFAULT`, `EXCLUDE`, `UNIQUE NULLS NOT DISTINCT` and virtual generated columns are missing.
- `TIME`, `TIMETZ`, `INET`, `CIDR`, `MONEY` and `BIT` are missing. `JSON` columns are stored like `JSONB`.
- Indexes can be `btree`, `gin`, `rum`, `hnsw` or `bm25`, but not `hash` or `brin`. `gist` only works with `gist_trgm_ops`, and on `GEOMETRY` and `GEOGRAPHY`, where queries do not use it yet.
- `INCLUDE (...)` works on `btree` and `gist` indexes, `UNIQUE` and `PRIMARY KEY`. Every index already leads to the whole row, so it only changes the catalog. A column that is also in the key is an error.
- PostGIS is limited to two dimensions and [the most common functions](sql.md#geometry-and-geography). Drivers that look up unknown types, such as tokio-postgres, cannot read these columns directly: select `ST_AsText(...)` or cast to `TEXT`.

**`COPY`**

- The binary format, `COPY ... FROM ... WHERE` and `ON_ERROR ignore` are missing.
- Files and programs on the server can't be used, only `STDIN` and `STDOUT`.

**Triggers**

- [Triggers](sql.md#triggers) can't be constraint triggers, event triggers or disabled with `ALTER TABLE`.
- Views are read-only without an `INSTEAD OF` trigger, also simple ones that PostgreSQL can update.
- `COPY ... FROM` fires `FOR EACH STATEMENT` triggers once for each part of the data, not once for all of it. A foreign key fires those of the other table once for all rows, not once for each parent row.

**Functions**

- [Functions you make](sql.md#functions) can't be used in `CHECK`, indexes and generated columns, and can nest 64 calls deep.
- A function you make can't have the name of a built-in one, also not in another schema. It doesn't see the rows that the running `INSERT`, `UPDATE` or `DELETE` has written so far.
- With `ORDER BY` and `LIMIT`, a function called in a subquery of the select list also runs for the rows that `LIMIT` leaves out.
- Many less common ones are missing, such as `to_char()`, `regexp_replace()`, `age()` and `pg_sleep()`.
- Regular expressions have no back references or lookaround.
- Text search has the `english` and `simple` configurations. `ts_headline()` and binary `TSVECTOR` parameters are missing.

**Errors and locks**

- Error messages don't include the position in the query, so `psql` can't point at the mistake.
- Some notices are not sent.
- Missing tables and columns are reported when a statement is prepared, but some other mistakes only when it runs. A function that does not exist is only reported once a row needs it.
- `FOR SHARE` locks rows as strictly as `FOR UPDATE`.

Found something else? [Open an issue](https://github.com/elitan/kvist/issues) with the query.
