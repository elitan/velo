# SQL extras

[← Back to the README](../README.md)

Kvist adds a few things to standard Postgres SQL. To create and manage branches, see [Branching](branching.md).

## Time travel

Read the current branch as it was earlier:

```sql
SELECT * FROM users AS OF '-5m';
```

## Live updates

```sql
LISTEN kvist_branch_main;          -- on main: fires on every commit
NOTIFY deploys, 'release-v3.2';
```

Notifications stay on their own branch.

## Full-text and vector search

These indexes live on the same copy-on-write pages as your tables, so they branch with your data.

```sql
CREATE INDEX docs_fts ON docs USING fts(body);
CREATE INDEX docs_vec ON docs USING hnsw(embedding vector_cosine_ops);

SELECT id, title
FROM docs
ORDER BY rrf(bm25_score(body, 'instant branching'), embedding <=> '[0.12, 0.88, 0.10]') DESC
LIMIT 10;
```
