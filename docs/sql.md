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

## Live updates

```sql
LISTEN kvist_branch_main;          -- on main: fires on every commit
NOTIFY deploys, 'release-v3.2';
```

Notifications stay on their own branch.

For live queries in React, see the [TypeScript SDK](../packages/README.md).

## Full-text and vector search

These indexes live on the same copy-on-write pages as your tables, so they branch with your data.

```sql
CREATE INDEX docs_fts ON docs USING bm25(body);
CREATE INDEX docs_vec ON docs USING hnsw(embedding vector_cosine_ops);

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

To combine both rankings with Reciprocal Rank Fusion, pass their ranks to `rrf_score(rank_a, rank_b)`.
