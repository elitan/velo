# SQL extras

[← Back to the README](../README.md)

Kvist adds a few things to standard Postgres SQL. To create and manage branches, see [Branching](branching.md).

## Time travel

Read the current branch as it was earlier:

```sql
SELECT * FROM users AS OF '-5m';
```

This reaches back [7 days by default](self-hosting.md#the-kvistdb-server).

Or pin the connection to an exact commit. It is read-only until you set it back:

```sql
SELECT kvist_current_commit();
SET kvist.as_of_commit = 42;       -- must be in this branch's history
SET kvist.as_of_commit = 'latest';
```

## Row locks and timeouts

`SELECT ... FOR UPDATE` locks rows until the transaction ends, with `NOWAIT` and `SKIP LOCKED` for job queues. It waits as long as needed unless you set `lock_timeout`. `statement_timeout` and Ctrl-C in `psql` stop a running query.

A client that disconnects also stops its statement: a running statement looks for its client every `client_connection_check_interval`. The default is 1 second. In PostgreSQL it is 0, which never looks and lets the statement finish. So if a client sends a write and leaves before the answer, the write is rolled back if it is still running at a look. A `COMMIT` that has started is not stopped.

If you embed Kvist in a program with a current-thread Tokio runtime, a disconnect is only seen after the statement.

## Sequences, enums and generated columns

These work as in PostgreSQL, also in migrations:

```sql
CREATE TYPE order_status AS ENUM ('new', 'paid');
ALTER TYPE order_status ADD VALUE 'packed' BEFORE 'paid';
ALTER TYPE order_status RENAME VALUE 'new' TO 'open';
ALTER TYPE order_status RENAME TO order_state;

CREATE SEQUENCE invoice_no START 1000 INCREMENT 10;
ALTER SEQUENCE invoice_no RESTART WITH 5000;

CREATE TABLE orders (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  invoice BIGINT DEFAULT nextval('invoice_no'),
  state order_state NOT NULL DEFAULT 'open',
  price NUMERIC(10, 2) NOT NULL,
  quantity INT NOT NULL,
  total NUMERIC GENERATED ALWAYS AS (price * quantity) STORED
);
```

A value is not handed out again after a rollback or a crash. A branch continues from where its parent was, so both can hand out the same values.

## Import and export

`COPY` reads and writes the text and CSV formats, so `\copy` in `psql` works:

```sql
COPY orders (price, quantity) FROM STDIN WITH (FORMAT csv, HEADER);
COPY (SELECT id, total FROM orders) TO STDOUT WITH (FORMAT csv, HEADER);
```

One `COPY ... FROM` takes at most 256 MiB. Set `KVIST_MAX_COPY_BYTES` on the server to change that.

## Live updates

```sql
LISTEN kvist_branch_main;          -- on main: fires on every commit
NOTIFY deploys, 'release-v3.2';
```

Notifications stay on their own branch.

For live queries in React, see the [TypeScript SDK](../packages/README.md).

## Functions

`CREATE FUNCTION` works with `LANGUAGE sql` and `LANGUAGE plpgsql`. Functions are part of a branch, like tables.

```sql
CREATE FUNCTION greeting(u users) RETURNS TEXT LANGUAGE sql STABLE
AS $$ SELECT format('Hello, %s!', u.name) $$;

CREATE FUNCTION greetings(size INT DEFAULT 10) RETURNS TABLE (id INT, message TEXT)
LANGUAGE plpgsql AS $$
BEGIN
  RETURN QUERY SELECT u.id, greeting(u) FROM users u ORDER BY u.name LIMIT size;
END $$;

SELECT * FROM greetings(5);
```

Overloads, default and named arguments, `OUT`, `VARIADIC`, `STRICT` and `SETOF` work. `SECURITY DEFINER` changes nothing, as every connection to a branch can do everything on it. A function that returns `TRIGGER` is for [triggers](#triggers).

## Triggers

`CREATE TRIGGER` works like in PostgreSQL. Triggers are part of a branch, like their table.

```sql
CREATE FUNCTION touch() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.updated_at := now();
  RETURN NEW;
END $$;

CREATE TRIGGER touch BEFORE UPDATE ON orders
FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*)
EXECUTE FUNCTION touch();
```

- `BEFORE` and `AFTER` work for `INSERT`, `UPDATE [OF columns]`, `DELETE` and `TRUNCATE`, `FOR EACH ROW` or `FOR EACH STATEMENT`. `INSTEAD OF` works on views.
- `AFTER` triggers can read all changed rows with `REFERENCING OLD TABLE AS a NEW TABLE AS b`.
- Triggers fire in the order of their names. If one fails, the whole statement is undone.
- Merging, resetting or restoring a branch does not fire triggers.

## Extensions

`CREATE EXTENSION` and `DROP EXTENSION` work for the extensions below, and `pg_extension` lists them. All of it is built in, so it also works without `CREATE EXTENSION`. A `VERSION` is stored as you give it, but changes nothing.

| Extension | What works |
|---|---|
| `vector` | [Vector search](#full-text-and-vector-search) |
| `pg_trgm` | All functions and operators, except `<<->` and its variants. Indexes with `gin_trgm_ops` or `gist_trgm_ops` |
| `pgcrypto` | `digest`, `gen_random_bytes` and `gen_random_uuid` |
| `rum` | Indexes on `TSVECTOR` columns, for `@@`. They are the same as `gin` indexes |
| `uuid-ossp` | `uuid_generate_v4` |
| `postgis` | [`GEOMETRY` and `GEOGRAPHY`](#geometry-and-geography) in two dimensions, with the most common functions |

An index with a trigram class speeds up `LIKE`, `ILIKE`, `%`, `<%` and `<<%`:

```sql
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE INDEX docs_title ON docs USING gin (title gin_trgm_ops);

SELECT id, title FROM docs WHERE title ILIKE '%branch%';
SELECT id, title FROM docs WHERE title % 'instnt branchng' ORDER BY title <-> 'instnt branchng';
```

## Geometry and geography

Columns can be `GEOMETRY` or `GEOGRAPHY`, with or without a type and an SRID. Clients get EWKB, as from PostGIS:

```sql
CREATE TABLE markets (id INT PRIMARY KEY, boundary GEOMETRY(MultiPolygon, 4326));
CREATE TABLE places (id INT PRIMARY KEY, location GEOGRAPHY(Point, 4326));
CREATE INDEX markets_boundary ON markets USING gist (boundary);
INSERT INTO markets VALUES (1, 'MULTIPOLYGON(((18 59, 19 59, 19 60, 18 60, 18 59)))');
INSERT INTO places VALUES (1, 'POINT(18.0686 59.3293)');

-- Which market is each place in?
SELECT p.id, m.id
FROM places p
JOIN markets m ON ST_Covers(m.boundary, p.location::geometry);

-- Places within 500 meters
SELECT id
FROM places
WHERE ST_DWithin(location, ST_SetSRID(ST_MakePoint(18.07, 59.33), 4326)::geography, 500);
```

| Kind | Functions |
|---|---|
| Predicates | `ST_Covers`, `ST_CoveredBy`, `ST_Contains`, `ST_Within`, `ST_Intersects`, `ST_DWithin` |
| Distance | `ST_Distance`: in the unit of the coordinates for `GEOMETRY`, in meters for `GEOGRAPHY` |
| Input | `ST_MakePoint`, `ST_Point`, `ST_GeomFromText`, `ST_GeomFromEWKT`, `ST_GeomFromWKB`, `ST_GeomFromEWKB`, `ST_GeomFromGeoJSON`, `ST_GeogFromText` |
| Output | `ST_AsText`, `ST_AsEWKT`, `ST_AsBinary`, `ST_AsEWKB`, `ST_AsGeoJSON`, `ST_X`, `ST_Y`, `ST_SRID`, `ST_SetSRID` |

- `gist` indexes on these columns are accepted, but queries do not use them yet: they compare every row.
- `GEOGRAPHY` is always SRID 4326. `ST_Covers` and `ST_CoveredBy` can only look for points in one; cast both sides to `GEOMETRY` for other shapes.
- Z and M coordinates and curves are an error.
- Optional arguments such as `use_spheroid` or the number of digits, the functions `geometry()` and `geography()`, and operators such as `<->` and `&&` are missing.

## Full-text and vector search

These indexes live on the same copy-on-write pages as your tables, so they branch with your data. The `VECTOR` type is built in, with or without `CREATE EXTENSION vector`.

```sql
CREATE INDEX docs_fts ON docs USING bm25(body);
CREATE INDEX docs_vec ON docs USING hnsw(embedding vector_cosine_ops);
CREATE INDEX docs_tsv ON docs USING gin(to_tsvector('english', body));

-- Full-text search
SELECT id, title
FROM docs
ORDER BY bm25_score(body, 'instant branching') DESC
LIMIT 10;

-- Vector search
SELECT id, title
FROM docs
ORDER BY embedding <=> '[0.12, 0.88, 0.10]'
LIMIT 10;
```

An `hnsw` index speeds up one operator. Name it when you create the index:

| Operator | Distance | Operator class |
|---|---|---|
| `<->` | Euclidean | `vector_l2_ops` (default) |
| `<=>` | Cosine | `vector_cosine_ops` |
| `<#>` | Negative inner product | `vector_ip_ops` |

Other operators still work, but compare every row. `ivfflat` indexes are created as `hnsw`, and index settings such as `WITH (m = 16)` have no effect. Older versions built every index for `<->`, so drop and recreate `<=>` and `<#>` indexes after an upgrade. A `WHERE` clause never costs results: if the index does not yield `LIMIT` matching rows, KvistDB compares all rows that match.

PostgreSQL text search works too, with the same results and ranks as in PostgreSQL:

```sql
SELECT id, title, ts_rank(to_tsvector('english', body), query) AS rank
FROM docs, websearch_to_tsquery('english', '"instant branching" or fork -merge') query
WHERE to_tsvector('english', body) @@ query
ORDER BY rank DESC
LIMIT 10;
```

You can also store documents in a `TSVECTOR` column, including a generated one, and index that with `gin`. The configurations are `english` (the default) and `simple`. Drop and recreate `gin` indexes on `to_tsvector(...)` that an older version made, as it left them empty; until then they are not used.

To combine both rankings with Reciprocal Rank Fusion, pass their ranks to `rrf_score(rank_a, rank_b)`. With a `LIMIT`, ordering by `bm25_score` uses the index and only scores documents that contain one of the words.
