# Branching SQL

[← Back to the README](../README.md)

These statements work over the standard PostgreSQL wire protocol, so you can run them from `psql` or any driver that lets you send raw SQL.

## Branches

```sql
CREATE BRANCH feat_billing FROM main;
CREATE BRANCH last_hour FROM main AS OF '-1h';   -- branch from the past
USE BRANCH feat_billing;
SHOW BRANCHES;
RESET BRANCH feat_billing TO main;
DROP BRANCH feat_billing;
```

## Read across branches and time

```sql
SELECT * FROM users@main;
SELECT * FROM users AS OF '-5m';
```

## Diff and merge

```sql
DIFF BRANCH main WITH feat_billing;              -- old values from main, new from the branch
MERGE BRANCH feat_billing INTO main;             -- stops if there is a conflict
MERGE BRANCH feat_billing INTO main WITH (CONFLICT = 'source');  -- the branch wins
MERGE BRANCH feat_billing INTO main WITH (CONFLICT = 'target');  -- main wins
```

A merge covers both rows and schema. It compares both branches with their common ancestor, down to the column.

## Speculative transactions

```sql
BEGIN SPECULATIVE;
DELETE FROM deployments WHERE status = 'failed';
SELECT count(*) FROM deployments;                -- look at the result
ROLLBACK;                                        -- or COMMIT MERGE to keep it
```

## Live updates

```sql
LISTEN kvist_branch_main;                        -- fires on every commit to main
NOTIFY deploys, 'release-v3.2';
```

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
