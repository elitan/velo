# PostgreSQL compatibility

[← Back to the README](../README.md)

KvistDB targets the **80% of PostgreSQL that powers ~95% of modern applications** while skipping decades of legacy C surface area:

| Supported in KvistDB Today | Intentionally Out of Scope |
|---|---|
| **Wire Protocol v3:** Simple & Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`), Text + Binary codecs, `COPY ... FROM STDIN`, `LISTEN`/`NOTIFY`; SCRAM-SHA-256 and TLS (see [self-hosting](self-hosting.md) for where they are available) | PL/pgSQL & server-side stored procedures / triggers |
| **Clients & ORMs:** `psql` (including `\dt`, `\dn`, `\l`), `sqlx`, `tokio-postgres`, `node-postgres`, `postgres.js`, **Drizzle ORM** migrations & CRUD | PostgreSQL C extension ABI |
| **Types:** `INT`/`BIGINT`/`SMALLINT`, `FLOAT`/`DOUBLE`, `NUMERIC`, `BOOL`, `TEXT`/`VARCHAR`, `BYTEA`, `UUID`, `DATE`/`TIMESTAMP`/`TIMESTAMPTZ`, `JSONB`, Arrays, `SERIAL`/`IDENTITY`, `TSVECTOR`/`TSQUERY`, `VECTOR(N)` | Table inheritance, rules, XML, geometric & range types |
| **SQL & ACID:** `SELECT/INSERT/UPDATE/DELETE`, `ON CONFLICT DO UPDATE/NOTHING`, `RETURNING`, `ALTER TABLE`, `JOIN`s, `GROUP BY`/`HAVING`, `DISTINCT ON`, CTEs (`WITH`, recursive), subqueries, window functions, `::cast`, `ILIKE`, POSIX regex (`~`/`~*`), `PK`/`UNIQUE`/`FK`/`CHECK`, `READ COMMITTED` (EvalPlanQual) + **8/8 Serializable SSI**, savepoints | Two-phase commit (`PREPARE TRANSACTION`) and logical replication slots |
| **Beyond Postgres:** 64-bit Commit DAG, microsecond branches, `AS OF` PITR, branchable JSONB GIN + BM25 FTS + HNSW Vector + RRF, pure-Rust HTTPS S3/R2 4 KB page tiering, TCP CoW read replicas | Postgres autovacuum tuning (`VACUUM` reclaims expired commit history instead) and PgBouncer |

## Known gaps

- **`NATURAL JOIN`** is not supported.
- **`COPY`** only reads the text format, not CSV or binary.
- **`DEFERRABLE INITIALLY DEFERRED`** constraints are checked at the end of each statement, not at commit.
- **`FOR SHARE`** locks rows as strictly as `FOR UPDATE`.
- **Regular expressions** have no back references or lookaround.
- **Prepared statements:** missing tables and columns are reported at `Parse`, but most other mistakes only at `Execute`. A function that does not exist is only reported once a row needs it.
- **Text search** has the `english` and `simple` configurations. `ts_headline()`, generated `TSVECTOR` columns and binary `TSVECTOR` parameters are missing.
- **`pg_sleep()`** and other less common built-in functions may be missing.

Found something else? [Open an issue](https://github.com/elitan/kvist/issues) with the query.
